//! One bounded message in each direction per connection. The owner-only pipe
//! keeps the title's control surface available to the local MCP process.

use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, SetNamedPipeHandleState, TransactNamedPipe,
    WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::core::BOOL;

use crate::{Tool, ToolError, ToolResult, valid_instance};

const MAX_MESSAGE: usize = 4096;
const IO_TIMEOUT_MS: u32 = 2000;
const CONNECT_TIMEOUT_MS: u32 = 250;

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reply {
    Ok { data: Value },
    Error { error: ToolError },
}

fn address(instance: &str) -> io::Result<Vec<u16>> {
    if !valid_instance(instance) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid VIctory MCP instance name"));
    }
    Ok(format!(r"\\.\pipe\victory-mcp-v1-{instance}").encode_utf16().chain([0]).collect())
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller passes a newly obtained, non-shared kernel handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: anonymous manual-reset event with default security.
    owned(unsafe { CreateEventW(null(), 1, 0, null()) })
}

pub(crate) struct Stop(OwnedHandle);

impl Stop {
    pub(crate) fn new() -> io::Result<Self> {
        event().map(Self)
    }

    pub(crate) fn signal(&self) {
        // SAFETY: self owns the live event.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }

    fn is_set(&self) -> bool {
        // SAFETY: self owns the live event.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
}

/// A pending operation may still refer to the caller's buffers after a wait
/// times out. Cancel it and collect the completion before returning to them.
fn transfer(
    handle: &OwnedHandle,
    stop: Option<&Stop>,
    timeout_ms: u32,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> BOOL,
) -> io::Result<usize> {
    let event = event()?;
    let mut operation = OVERLAPPED { hEvent: event.as_raw_handle(), ..Default::default() };
    let operation = &raw mut operation;
    let handle = handle.as_raw_handle();
    let started = start(handle, operation);
    let mut bytes = 0;
    if started == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
        // SAFETY: both event handles outlive the wait. The operation has been
        // started with a buffer and OVERLAPPED that stay live until completion.
        let wait = unsafe {
            match stop {
                Some(stop) => {
                    let handles = [event.as_raw_handle(), stop.0.as_raw_handle()];
                    WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout_ms)
                }
                None => WaitForSingleObject(event.as_raw_handle(), timeout_ms),
            }
        };
        if wait != WAIT_OBJECT_0 {
            let error = match wait {
                WAIT_TIMEOUT => io::Error::new(io::ErrorKind::TimedOut, "VIctory pipe I/O timed out"),
                WAIT_FAILED => io::Error::last_os_error(),
                _ => io::Error::new(io::ErrorKind::Interrupted, "VIctory pipe is stopping"),
            };
            // SAFETY: even if cancellation races with a successful operation,
            // the blocking result call waits until the kernel is done with it.
            unsafe {
                CancelIoEx(handle, operation);
                GetOverlappedResult(handle, operation, &mut bytes, 1);
            }
            return Err(error);
        }
    }
    // SAFETY: the operation finished inline or its event signalled completion.
    if unsafe { GetOverlappedResult(handle, operation, &mut bytes, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes as usize)
}

pub(crate) struct Listener(OwnedHandle);

impl Listener {
    pub(crate) fn bind(instance: &str) -> io::Result<Self> {
        let address = address(instance)?;
        let owner_only: Vec<_> = "D:P(A;;GA;;;OW)".encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        // SAFETY: valid NUL-terminated SDDL with an Owner Rights ACE and room for the result.
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(
            owner_only.as_ptr(), SDDL_REVISION_1, &mut descriptor, null_mut(),
        ) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: address and security descriptor are live through creation.
        let handle = owned(unsafe { CreateNamedPipeW(
            address.as_ptr(), PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
            1, MAX_MESSAGE as u32, MAX_MESSAGE as u32, CONNECT_TIMEOUT_MS, &attributes,
        ) });
        // SAFETY: the descriptor was allocated by the SDDL converter and can now be released.
        unsafe { LocalFree(descriptor) };
        handle.map(Self)
    }

    pub(crate) fn serve(self, stop: &Stop, mut dispatch: impl FnMut(Tool) -> ToolResult<Value>) -> io::Result<()> {
        while !stop.is_set() {
            // SAFETY: transfer keeps the operation alive until completion.
            let connection = transfer(&self.0, Some(stop), INFINITE, |handle, operation| unsafe {
                ConnectNamedPipe(handle, operation)
            });
            if let Err(error) = connection {
                match error.raw_os_error() {
                    Some(code) if code == ERROR_PIPE_CONNECTED as i32 => {}
                    Some(code) if code == ERROR_NO_DATA as i32 => {
                        self.disconnect();
                        continue;
                    }
                    _ if stop.is_set() => break,
                    _ => return Err(error),
                }
            }
            let _ = self.serve_one(stop, &mut dispatch);
            self.disconnect();
        }
        Ok(())
    }

    fn disconnect(&self) {
        // SAFETY: there are no outstanding operations on this server handle.
        unsafe { DisconnectNamedPipe(self.0.as_raw_handle()) };
    }

    fn read(&self, stop: &Stop, buffer: &mut [u8]) -> io::Result<usize> {
        // SAFETY: buffer is writable and remains borrowed through completion.
        transfer(&self.0, Some(stop), IO_TIMEOUT_MS, |handle, operation| unsafe {
            ReadFile(handle, buffer.as_mut_ptr(), buffer.len() as u32, null_mut(), operation)
        })
    }

    fn serve_one(&self, stop: &Stop, dispatch: &mut impl FnMut(Tool) -> ToolResult<Value>) -> io::Result<()> {
        let mut request = [0; MAX_MESSAGE];
        let size = self.read(stop, &mut request)?;
        let result = match serde_json::from_slice(&request[..size]) {
            Ok(tool) => dispatch(tool),
            Err(_) => Err(ToolError::new("invalid_request", "Invalid VIctory bridge message.")),
        };
        let reply = serde_json::to_vec(&match result {
            Ok(data) => Reply::Ok { data },
            Err(error) => Reply::Error { error },
        })?;
        if reply.len() > MAX_MESSAGE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "VIctory bridge reply exceeds the message limit"));
        }
        // SAFETY: reply remains borrowed until the write completes.
        transfer(&self.0, Some(stop), IO_TIMEOUT_MS, |handle, operation| unsafe {
            WriteFile(handle, reply.as_ptr(), reply.len() as u32, null_mut(), operation)
        })?;
        // Wait for the client to read and close. DisconnectNamedPipe would
        // discard unread bytes and FlushFileBuffers would wait without a limit.
        let _ = self.read(stop, &mut [0]);
        Ok(())
    }
}

fn connect(address: &[u16]) -> io::Result<OwnedHandle> {
    // SAFETY: address is NUL-terminated. Identification QoS prevents the
    // named pipe server from impersonating this client.
    let open = || owned(unsafe { CreateFileW(
        address.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null(), OPEN_EXISTING,
        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, null_mut(),
    ) });
    let pipe = match open() {
        Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
            // SAFETY: address stays alive for the bounded wait.
            if unsafe { WaitNamedPipeW(address.as_ptr(), CONNECT_TIMEOUT_MS) } == 0 {
                return Err(io::Error::last_os_error());
            }
            open()?
        }
        result => result?,
    };
    // SAFETY: the client pipe is live and PIPE_READMODE_MESSAGE is a valid mode here.
    if unsafe { SetNamedPipeHandleState(pipe.as_raw_handle(), &PIPE_READMODE_MESSAGE, null(), null()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pipe)
}

fn transport_error(error: io::Error) -> ToolError {
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_FILE_NOT_FOUND) => ToolError::new("game_unavailable", "No game bridge is listening. Start VIctory with VICTORY_MCP=1 and check the instance name."),
        Some(ERROR_PIPE_BUSY | ERROR_SEM_TIMEOUT) => ToolError::new("bridge_busy", "This game bridge is serving another request."),
        _ => ToolError::new("bridge_io", error.to_string()),
    }
}

pub(crate) fn call(instance: &str, tool: Tool) -> ToolResult<Value> {
    let address = address(instance).map_err(transport_error)?;
    let pipe = connect(&address).map_err(transport_error)?;
    let request = serde_json::to_vec(&tool).map_err(|error| ToolError::new("wire_format", error.to_string()))?;
    let mut reply = [0; MAX_MESSAGE];
    // SAFETY: both message buffers stay live until transfer completes or drains cancellation.
    let timeout = match tool {
        Tool::GameScreenshot => IO_TIMEOUT_MS + crate::SCREENSHOT_TIMEOUT.as_millis() as u32,
        _ => IO_TIMEOUT_MS,
    };
    let size = transfer(&pipe, None, timeout, |handle, operation| unsafe {
        TransactNamedPipe(handle, request.as_ptr().cast(), request.len() as u32,
            reply.as_mut_ptr().cast(), reply.len() as u32, null_mut(), operation)
    }).map_err(transport_error)?;
    match serde_json::from_slice(&reply[..size]).map_err(|error| ToolError::new("wire_format", error.to_string()))? {
        Reply::Ok { data } => Ok(data),
        Reply::Error { error } => Err(error),
    }
}
