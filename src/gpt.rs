use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const SECTOR_SIZE: u64 = 512;
const ALIGN_SECTORS: u64 = 2048; // 1 MiB alignment
const ESP_SECTORS: u64 = 512 * 1024 * 1024 / SECTOR_SIZE; // 512 MiB

// EFI System Partition: C12A7328-F81F-11D2-BA4B-00A0C93EC93B
const ESP_TYPE_GUID: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

// Linux x86-64 root (/): 4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709
const LINUX_ROOT_GUID: [u8; 16] = [
    0xe3, 0xbc, 0x68, 0x4f, 0xcd, 0xe8, 0xb1, 0x4d, 0x96, 0xe7, 0xfb, 0xca, 0xf9, 0x84, 0xb7, 0x09,
];

// Linux Swap: 0657FD6D-A4AB-43C4-84E5-0933C84B4F4F
const LINUX_SWAP_GUID: [u8; 16] = [
    0x6d, 0xfd, 0x57, 0x06, 0xab, 0xa4, 0xc4, 0x43, 0x84, 0xe5, 0x09, 0x33, 0xc8, 0x4b, 0x4f, 0x4f,
];

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn random_guid() -> [u8; 16] {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    // RFC 4122 v4 bits
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    buf
}

fn write_utf16le_name(dst: &mut [u8], name: &str) {
    for (i, ch) in name.encode_utf16().take(dst.len() / 2).enumerate() {
        let bytes = ch.to_le_bytes();
        dst[i * 2] = bytes[0];
        dst[i * 2 + 1] = bytes[1];
    }
}

fn encode_entry(type_guid: [u8; 16], part_guid: [u8; 16], first_lba: u64, last_lba: u64, name: &str) -> [u8; 128] {
    let mut entry = [0u8; 128];
    entry[0..16].copy_from_slice(&type_guid);
    entry[16..32].copy_from_slice(&part_guid);
    entry[32..40].copy_from_slice(&first_lba.to_le_bytes());
    entry[40..48].copy_from_slice(&last_lba.to_le_bytes());
    write_utf16le_name(&mut entry[56..128], name);
    entry
}

#[allow(clippy::too_many_arguments)]
fn encode_header(
    my_lba: u64,
    alt_lba: u64,
    first_usable_lba: u64,
    last_usable_lba: u64,
    disk_guid: [u8; 16],
    entries_lba: u64,
    entries_crc: u32,
) -> [u8; 512] {
    let mut hdr = [0u8; 512];
    hdr[0..8].copy_from_slice(b"EFI PART");
    hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // revision 1.0
    hdr[12..16].copy_from_slice(&92u32.to_le_bytes()); // header size
    hdr[24..32].copy_from_slice(&my_lba.to_le_bytes());
    hdr[32..40].copy_from_slice(&alt_lba.to_le_bytes());
    hdr[40..48].copy_from_slice(&first_usable_lba.to_le_bytes());
    hdr[48..56].copy_from_slice(&last_usable_lba.to_le_bytes());
    hdr[56..72].copy_from_slice(&disk_guid);
    hdr[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    hdr[80..84].copy_from_slice(&128u32.to_le_bytes()); // num entries
    hdr[84..88].copy_from_slice(&128u32.to_le_bytes()); // entry size
    hdr[88..92].copy_from_slice(&entries_crc.to_le_bytes());

    let hdr_crc = crc32(&hdr[0..92]);
    hdr[16..20].copy_from_slice(&hdr_crc.to_le_bytes());
    hdr
}

fn encode_protective_mbr(total_sectors: u64) -> [u8; 512] {
    let mut mbr = [0u8; 512];
    let part_len = total_sectors.saturating_sub(1).min(u32::MAX as u64) as u32;
    let p = &mut mbr[446..462];
    p[0] = 0x00; // non-bootable
    p[1] = 0x00;
    p[2] = 0x02;
    p[3] = 0x00;
    p[4] = 0xee; // GPT protective
    p[5] = 0xff;
    p[6] = 0xff;
    p[7] = 0xff;
    p[8..12].copy_from_slice(&1u32.to_le_bytes());
    p[12..16].copy_from_slice(&part_len.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xaa;
    mbr
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PartRole {
    Efi,
    Swap,
    Root,
    Data,
}

#[derive(Clone)]
pub struct GptPartSpec {
    pub role: PartRole,
    /// Size in MiB; 0 means "use all remaining space" (only valid on the last partition).
    pub size_mib: u64,
    pub name: String,
}

/// Writes a fresh GPT partition table (512 MiB EFI System Partition + optional Swap + Linux root).
#[allow(dead_code)]
pub fn write_gpt(device: &Path) -> Result<()> {
    write_gpt_layout(device, 0)
}

pub fn write_gpt_layout(device: &Path, swap_mib: u64) -> Result<()> {
    let mut specs = vec![GptPartSpec {
        role: PartRole::Efi,
        size_mib: 512,
        name: "EFI System".into(),
    }];
    if swap_mib > 0 {
        specs.push(GptPartSpec {
            role: PartRole::Swap,
            size_mib: swap_mib,
            name: "Linux Swap".into(),
        });
    }
    specs.push(GptPartSpec {
        role: PartRole::Root,
        size_mib: 0,
        name: "SlickOS Root".into(),
    });
    write_gpt_custom(device, &specs)
}

pub fn write_gpt_custom(device: &Path, specs: &[GptPartSpec]) -> Result<()> {
    if specs.is_empty() || specs.len() > 128 {
        bail!("partition count must be between 1 and 128");
    }
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)
        .with_context(|| format!("cannot open {} for writing", device.display()))?;

    let size_bytes = f.seek(SeekFrom::End(0))?;
    let total_sectors = size_bytes / SECTOR_SIZE;
    let first_usable = 34u64;
    let last_usable = total_sectors.saturating_sub(34);
    let max_aligned_end = (last_usable / ALIGN_SECTORS) * ALIGN_SECTORS - 1;

    let mut cursor = ALIGN_SECTORS;
    let mut entries = vec![0u8; 128 * 128];

    for (idx, spec) in specs.iter().enumerate() {
        let is_last = idx + 1 == specs.len();
        let type_guid = match spec.role {
            PartRole::Efi => ESP_TYPE_GUID,
            PartRole::Swap => LINUX_SWAP_GUID,
            PartRole::Root | PartRole::Data => LINUX_ROOT_GUID,
        };
        let end = if spec.size_mib == 0 {
            if !is_last {
                bail!("only the last partition may use remaining space (size_mib = 0)");
            }
            max_aligned_end
        } else {
            let sectors = ((spec.size_mib * 1024 * 1024 / SECTOR_SIZE) / ALIGN_SECTORS)
                .max(1)
                * ALIGN_SECTORS;
            cursor + sectors - 1
        };

        if end <= cursor || end > last_usable {
            bail!(
                "disk {} does not have enough space for partition '{}' ({} MiB)",
                device.display(),
                spec.name,
                spec.size_mib
            );
        }

        let off = idx * 128;
        entries[off..off + 128].copy_from_slice(&encode_entry(
            type_guid,
            random_guid(),
            cursor,
            end,
            &spec.name,
        ));
        cursor = end + 1;
    }

    let entries_crc = crc32(&entries);
    let disk_guid = random_guid();
    let mbr = encode_protective_mbr(total_sectors);
    let primary_hdr = encode_header(
        1,
        total_sectors - 1,
        first_usable,
        last_usable,
        disk_guid,
        2,
        entries_crc,
    );
    let backup_entries_lba = total_sectors - 33;
    let backup_hdr = encode_header(
        total_sectors - 1,
        1,
        first_usable,
        last_usable,
        disk_guid,
        backup_entries_lba,
        entries_crc,
    );

    f.seek(SeekFrom::Start(0))?;
    f.write_all(&mbr)?;
    f.write_all(&primary_hdr)?;
    f.write_all(&entries)?;

    f.seek(SeekFrom::Start(backup_entries_lba * SECTOR_SIZE))?;
    f.write_all(&entries)?;
    f.write_all(&backup_hdr)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn writes_valid_gpt_headers_and_entries() {
        let dir = std::env::temp_dir();
        let img = dir.join(format!("slick_gpt_test_{}.img", std::process::id()));
        let size = 1024 * 1024 * 1024u64; // 1 GiB sparse
        {
            let f = File::create(&img).unwrap();
            f.set_len(size).unwrap();
        }

        write_gpt(&img).unwrap();

        let mut f = File::open(&img).unwrap();
        let mut hdr = [0u8; 512];
        f.seek(SeekFrom::Start(512)).unwrap();
        f.read_exact(&mut hdr).unwrap();
        assert_eq!(&hdr[0..8], b"EFI PART");
        let saved_crc = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
        hdr[16..20].fill(0);
        assert_eq!(crc32(&hdr[0..92]), saved_crc);

        let mut backup = [0u8; 512];
        f.seek(SeekFrom::Start(size - 512)).unwrap();
        f.read_exact(&mut backup).unwrap();
        assert_eq!(&backup[0..8], b"EFI PART");

        let _ = std::fs::remove_file(&img);
    }
}
