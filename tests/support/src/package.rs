const CENTRAL_HEADER_BYTES: usize = 46;
const CRC_POLYNOMIAL: u32 = 0xEDB8_8320;
const END_RECORD_BYTES: usize = 22;
const LOCAL_HEADER_BYTES: usize = 30;

const PART_NAMES: [&[u8]; 4] = [
    b"word/document.xml",
    b"word/styles.xml",
    b"word/numbering.xml",
    b"word/_rels/document.xml.rels",
];

pub const PART_SEPARATOR: u8 = 0;
const SIGNATURE_CENTRAL: u32 = 0x0201_4b50;
const SIGNATURE_END: u32 = 0x0605_4b50;
const SIGNATURE_LOCAL: u32 = 0x0403_4b50;
const ZIP_VERSION: u16 = 20;

#[derive(Clone, Copy, Debug)]
struct Entry {
    crc: u32,
    offset: u32,
    part: usize,
    size: u32,
}

fn central_header(entry: Entry) -> Vec<u8> {
    assert!(entry.part < PART_NAMES.len());

    let name = PART_NAMES[entry.part];

    let header = [
        &SIGNATURE_CENTRAL.to_le_bytes()[..],
        &ZIP_VERSION.to_le_bytes(),
        &ZIP_VERSION.to_le_bytes(),
        &[0u8; 8],
        &entry.crc.to_le_bytes(),
        &entry.size.to_le_bytes(),
        &entry.size.to_le_bytes(),
        &field_u16(name.len(), "part name length").to_le_bytes(),
        &[0u8; 12],
        &entry.offset.to_le_bytes(),
        name,
    ]
    .concat();

    assert!(header.len() == CENTRAL_HEADER_BYTES + name.len());

    header
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;

    assert!(u32::try_from(bytes.len()).is_ok_and(|length| length < u32::MAX));

    for &byte in bytes {
        crc ^= u32::from(byte);

        for _ in 0..u8::BITS {
            let mask = (crc & 1).wrapping_neg();

            crc = (crc >> 1u32) ^ (CRC_POLYNOMIAL & mask);
        }
    }

    !crc
}

fn directory_write(archive: &mut Vec<u8>, entries: &[Entry]) {
    assert!(!entries.is_empty());
    assert!(entries.len() <= PART_NAMES.len());

    let directory_offset = field_u32(archive.len(), "directory offset");

    for &entry in entries {
        archive.extend_from_slice(&central_header(entry));
    }

    let directory_size = field_u32(archive.len(), "directory end") - directory_offset;
    let entry_count = field_u16(entries.len(), "entry count");

    let end = [
        &SIGNATURE_END.to_le_bytes()[..],
        &[0u8; 4],
        &entry_count.to_le_bytes(),
        &entry_count.to_le_bytes(),
        &directory_size.to_le_bytes(),
        &directory_offset.to_le_bytes(),
        &[0u8; 2],
    ]
    .concat();

    assert!(end.len() == END_RECORD_BYTES);

    archive.extend_from_slice(&end);
}

#[must_use]
pub fn docx_package(input: &[u8]) -> Vec<u8> {
    let mut archive = Vec::with_capacity(input.len() + 512);
    let mut entries = Vec::with_capacity(PART_NAMES.len());
    let parts = input.splitn(PART_NAMES.len(), |&byte| byte == PART_SEPARATOR);

    for (part, data) in parts.enumerate() {
        if part > 0 {
            if data.is_empty() {
                continue;
            }
        }

        entries.push(entry_write(&mut archive, part, data));
    }

    directory_write(&mut archive, &entries);

    archive
}

fn entry_write(archive: &mut Vec<u8>, part: usize, data: &[u8]) -> Entry {
    assert!(part < PART_NAMES.len());

    let entry = Entry {
        crc: crc32(data),
        offset: field_u32(archive.len(), "entry offset"),
        part,
        size: field_u32(data.len(), "part size"),
    };

    let header = local_header(entry);

    archive.extend_from_slice(&header);
    archive.extend_from_slice(data);

    assert!(archive.len() == entry.offset as usize + header.len() + data.len());

    entry
}

fn field_u16(value: usize, field: &str) -> u16 {
    assert_ne!(field, "");
    assert!(value & !usize::from(u16::MAX) == 0, "{field} {value} does not fit a 16-bit zip field");

    let Ok(narrowed) = u16::try_from(value) else { unreachable!("{value} does not fit in a u16") };

    assert!(usize::from(narrowed) == value);

    narrowed
}

fn field_u32(value: usize, field: &str) -> u32 {
    assert_ne!(field, "");
    assert!(value & !(u32::MAX as usize) == 0, "{field} {value} does not fit a 32-bit zip field");

    let Ok(narrowed) = u32::try_from(value) else { unreachable!("{value} does not fit in a u32") };

    assert!(u64::from(narrowed) == value as u64);

    narrowed
}

fn local_header(entry: Entry) -> Vec<u8> {
    assert!(entry.part < PART_NAMES.len());

    let name = PART_NAMES[entry.part];

    let header = [
        &SIGNATURE_LOCAL.to_le_bytes()[..],
        &ZIP_VERSION.to_le_bytes(),
        &[0u8; 8],
        &entry.crc.to_le_bytes(),
        &entry.size.to_le_bytes(),
        &entry.size.to_le_bytes(),
        &field_u16(name.len(), "part name length").to_le_bytes(),
        &[0u8; 2],
        name,
    ]
    .concat();

    assert!(header.len() == LOCAL_HEADER_BYTES + name.len());

    header
}
