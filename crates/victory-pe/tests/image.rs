//! The PE reader's public contract on a synthetic image: the console
//! subsystem, no imports, and a section's RVA mapping to its file offset.

use victory_pe::ImageInfo;

fn image() -> Vec<u8> {
    let mut bytes = vec![0u8; 0x400];
    bytes[0..2].copy_from_slice(b"MZ");
    bytes[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");

    // COFF header.
    let coff = 0x44;
    bytes[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
    bytes[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // one section
    bytes[coff + 16..coff + 18].copy_from_slice(&0xF0u16.to_le_bytes()); // optional size
    bytes[coff + 18..coff + 20].copy_from_slice(&0x0022u16.to_le_bytes()); // executable, large address aware

    // PE32+ optional header.
    let opt = 0x58;
    bytes[opt..opt + 2].copy_from_slice(&0x20Bu16.to_le_bytes());
    bytes[opt + 4..opt + 8].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfCode
    bytes[opt + 16..opt + 20].copy_from_slice(&0x1000u32.to_le_bytes()); // entry point
    bytes[opt + 20..opt + 24].copy_from_slice(&0x1000u32.to_le_bytes()); // BaseOfCode
    bytes[opt + 24..opt + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes()); // ImageBase
    bytes[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
    bytes[opt + 36..opt + 40].copy_from_slice(&0x200u32.to_le_bytes()); // FileAlignment
    bytes[opt + 48..opt + 50].copy_from_slice(&6u16.to_le_bytes()); // subsystem version
    bytes[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes()); // SizeOfImage
    bytes[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfHeaders
    bytes[opt + 68..opt + 70].copy_from_slice(&3u16.to_le_bytes()); // WINDOWS_CUI
    bytes[opt + 72..opt + 80].copy_from_slice(&0x100000u64.to_le_bytes());
    bytes[opt + 80..opt + 88].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[opt + 88..opt + 96].copy_from_slice(&0x100000u64.to_le_bytes());
    bytes[opt + 96..opt + 104].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());

    // One .text section.
    let section = 0x148;
    bytes[section..section + 8].copy_from_slice(b".text\0\0\0");
    bytes[section + 8..section + 12].copy_from_slice(&0x10u32.to_le_bytes()); // VirtualSize
    bytes[section + 12..section + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
    bytes[section + 16..section + 20].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfRawData
    bytes[section + 20..section + 24].copy_from_slice(&0x200u32.to_le_bytes()); // PointerToRawData
    bytes[section + 36..section + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes()); // code, read, execute
    bytes
}

#[test]
fn a_console_image_reports_its_subsystem_and_section() {
    let info = ImageInfo::parse(&image()).unwrap();
    assert!(!info.is_dll());
    assert_eq!(info.subsystem_name(), "windows-cui");
    assert_eq!(info.import_count(), 0);
    assert_eq!(info.rva_to_file_offset(0x1000), Some(0x200));
}

#[test]
fn a_file_that_is_not_an_image_is_refused() {
    assert!(ImageInfo::parse(b"not a PE").is_err());
}
