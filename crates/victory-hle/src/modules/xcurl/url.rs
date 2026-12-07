use super::*;

pub(crate) type UrlCode = c_int;
pub(crate) const CURLUE_OK: UrlCode = 0;
pub(crate) const CURLUE_BAD_HANDLE: UrlCode = 1;
pub(crate) const CURLUE_BAD_PARTPOINTER: UrlCode = 2;
pub(crate) const CURLUE_MALFORMED_INPUT: UrlCode = 3;
pub(crate) const CURLUE_UNKNOWN_PART: UrlCode = 9;
/// The "no such part" code of part `index`: `CURLUE_NO_SCHEME` (10) and on
/// for scheme, user, password, options, host and port, then query and
/// fragment; the zone id answers as the options do.
pub(crate) fn no_part(index: usize) -> UrlCode {
    match index {
        1..=6 => 9 + index as UrlCode,
        8 => 16,
        9 => 17,
        _ => 13,
    }
}

pub(crate) const URL: c_int = 0;
pub(crate) const PARTS: usize = 11;

#[derive(Clone, Default)]
pub struct Url {
    /// By `CURLUPart` (the whole URL, 0, is made of the others).
    pub(crate) parts: [Option<String>; PARTS],
}

impl Url {
    /// `scheme://[user[:password]@]host[:port][/path][?query][#fragment]`.
    pub(crate) fn parse(&mut self, url: &str) -> bool {
        let Some((scheme, rest)) = url.split_once("://") else {
            return false;
        };
        let (rest, fragment) = rest.split_once('#').map_or((rest, None), |(a, b)| (a, Some(b)));
        let (rest, query) = rest.split_once('?').map_or((rest, None), |(a, b)| (a, Some(b)));
        let (authority, path) = rest.find('/').map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
        let (user_info, host_port) = authority.rsplit_once('@').map_or((None, authority), |(a, b)| (Some(a), b));
        let (user, password) = match user_info {
            Some(u) => u.split_once(':').map_or((Some(u), None), |(a, b)| (Some(a), Some(b))),
            None => (None, None),
        };
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) if !p.contains(']') && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
            _ => (host_port, None),
        };
        if host.is_empty() {
            return false;
        }
        let owned = |s: Option<&str>| s.map(str::to_owned);
        self.parts = Default::default();
        self.parts[1] = Some(scheme.to_owned());
        self.parts[2] = owned(user);
        self.parts[3] = owned(password);
        self.parts[5] = Some(host.to_owned());
        self.parts[6] = owned(port);
        self.parts[7] = Some(path.to_owned());
        self.parts[8] = owned(query);
        self.parts[9] = owned(fragment);
        true
    }

    pub(crate) fn whole(&self) -> Option<String> {
        let p = &self.parts;
        let mut out = format!("{}://", p[1].as_deref()?);
        if let Some(user) = &p[2] {
            out.push_str(user);
            if let Some(password) = &p[3] {
                out.push(':');
                out.push_str(password);
            }
            out.push('@');
        }
        out.push_str(p[5].as_deref()?);
        if let Some(port) = &p[6] {
            out.push(':');
            out.push_str(port);
        }
        out.push_str(p[7].as_deref().unwrap_or("/"));
        if let Some(query) = &p[8] {
            out.push('?');
            out.push_str(query);
        }
        if let Some(fragment) = &p[9] {
            out.push('#');
            out.push_str(fragment);
        }
        Some(out)
    }
}

pub(crate) fn url<'a>(u: *mut Url) -> Option<&'a mut Url> {
    // SAFETY: a handle from `curl_url` or null.
    unsafe { u.as_mut() }
}

pub extern "C" fn curl_url() -> *mut Url {
    Box::into_raw(Box::default())
}
pub extern "C" fn curl_url_cleanup(u: *mut Url) {
    if !u.is_null() {
        // SAFETY: made by `curl_url` or `curl_url_dup`.
        drop(unsafe { Box::from_raw(u) });
    }
}
pub extern "C" fn curl_url_dup(u: *mut Url) -> *mut Url {
    url(u).map_or(std::ptr::null_mut(), |u| Box::into_raw(Box::new(u.clone())))
}
/// `curl_url_set(url, part, content, flags)`: a whole URL is split into its
/// parts; null content clears a part.
pub extern "C" fn curl_url_set(u: *mut Url, what: c_int, content: *const c_char, _flags: c_uint) -> UrlCode {
    let Some(u) = url(u) else {
        return CURLUE_BAD_HANDLE;
    };
    let Some(index) = usize::try_from(what).ok().filter(|&i| i < PARTS) else {
        return CURLUE_UNKNOWN_PART;
    };
    let value = text(content).map(|c| c.to_string_lossy().into_owned());
    if what == URL {
        return match value {
            Some(v) if u.parse(&v) => CURLUE_OK,
            Some(_) => CURLUE_MALFORMED_INPUT,
            None => {
                *u = Url::default();
                CURLUE_OK
            }
        };
    }
    u.parts[index] = value;
    CURLUE_OK
}
/// `curl_url_get(url, part, out, flags)`: a copy the title frees with
/// `curl_free`, or the "no such part" code.
pub extern "C" fn curl_url_get(u: *mut Url, what: c_int, out: *mut *mut c_char, _flags: c_uint) -> UrlCode {
    let Some(u) = url(u) else {
        return CURLUE_BAD_HANDLE;
    };
    if out.is_null() {
        return CURLUE_BAD_PARTPOINTER;
    }
    let Some(index) = usize::try_from(what).ok().filter(|&i| i < PARTS) else {
        return CURLUE_UNKNOWN_PART;
    };
    let value = match what {
        URL => u.whole(),
        // A URL always has a path.
        7 => Some(u.parts[7].clone().unwrap_or_else(|| "/".into())),
        _ => u.parts[index].clone(),
    };
    // SAFETY: the title's out parameter.
    unsafe { out.write(std::ptr::null_mut()) };
    match value {
        Some(v) => {
            // SAFETY: as above.
            unsafe { out.write(give(v.as_bytes())) };
            CURLUE_OK
        }
        None if what == URL => CURLUE_MALFORMED_INPUT,
        None => no_part(index),
    }
}

// Versions.

pub extern "C" fn curl_version() -> *const c_char {
    c"libcurl/7.76.0 (VIctory, offline)".as_ptr()
}

/// `curl_version_info_data` up to `CURLVERSION_SIXTH`: the version, no SSL,
/// no zlib, HTTP and HTTPS (the protocols titles ask for), nothing else.
#[repr(C)]
pub struct VersionInfo {
    pub(crate) age: c_int,
    pub(crate) version: *const c_char,
    pub(crate) version_num: c_uint,
    pub(crate) host: *const c_char,
    pub(crate) features: c_int,
    pub(crate) ssl_version: *const c_char,
    pub(crate) ssl_version_num: c_long,
    pub(crate) libz_version: *const c_char,
    pub(crate) protocols: *const *const c_char,
    pub(crate) ares: *const c_char,
    pub(crate) ares_num: c_int,
    pub(crate) libidn: *const c_char,
    pub(crate) iconv_ver_num: c_int,
    pub(crate) libssh_version: *const c_char,
    pub(crate) brotli_ver_num: c_uint,
    pub(crate) brotli_version: *const c_char,
    pub(crate) nghttp2_ver_num: c_uint,
    pub(crate) nghttp2_version: *const c_char,
    pub(crate) quic_version: *const c_char,
}
