//! MFT record, attribute, and data-run parsing.
//!
//! An NTFS volume's `$MFT` is an array of fixed-size records. Each record is a
//! `FILE` record carrying a set of attributes; the ones this crate needs are
//! `$FILE_NAME` (0x30) for the name, parent reference, and timestamps, and
//! `$DATA` (0x80) for the size and, for `$MFT` itself, the run list that locates
//! the rest of the MFT.

/// `$STANDARD_INFORMATION` attribute type.
pub const ATTR_STANDARD_INFORMATION: u32 = 0x10;
/// `$FILE_NAME` attribute type.
pub const ATTR_FILE_NAME: u32 = 0x30;
/// `$VOLUME_INFORMATION` attribute type (in the `$Volume` metadata file).
pub const ATTR_VOLUME_INFORMATION: u32 = 0x70;
/// `$DATA` attribute type.
pub const ATTR_DATA: u32 = 0x80;
/// The end-of-attributes marker.
pub const ATTR_END: u32 = 0xFFFF_FFFF;

/// The fixed part of an attribute header: the type, the length, the
/// resident/non-resident flag at +8, and the name fields this parser reads.
const ATTR_HEADER_LEN: usize = 0x10;

/// The MFT record number of the root directory.
pub const ROOT_RECORD: u64 = 5;

/// The MFT record number of the `$Volume` metadata file, whose
/// `$VOLUME_INFORMATION` attribute carries the volume dirty flag.
pub const VOLUME_RECORD: u64 = 3;

/// `$VOLUME_INFORMATION` flag: the volume was not cleanly unmounted.
pub const VOLUME_DIRTY: u16 = 0x0001;

/// The number of NTFS metadata records (0..=15) that are not user files.
pub const FIRST_USER_RECORD: u64 = 16;

/// A parsed `$FILE_NAME` attribute value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileName {
    /// The parent directory's MFT record number.
    pub parent: u64,
    /// The file name (UTF-8).
    pub name: String,
    /// Last-modified time as Unix seconds.
    pub mtime: i64,
    /// The real (logical) size in bytes.
    pub real_size: u64,
    /// Whether the `FILE_ATTRIBUTE_DIRECTORY` flag is set.
    pub is_dir: bool,
    /// The name namespace: 0 POSIX, 1 Win32, 2 DOS, 3 Win32 & DOS.
    pub namespace: u8,
}

/// A parsed MFT record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftRecord {
    /// The record number.
    pub number: u64,
    /// Whether the record is in use.
    pub in_use: bool,
    /// Whether the record is a directory.
    pub is_dir: bool,
    /// The `$FILE_NAME` attribute, if present.
    pub file_name: Option<FileName>,
    /// Last-modified time from `$STANDARD_INFORMATION` (Unix seconds), or 0.
    pub mtime: i64,
    /// The `$DATA` size in bytes (0 when absent).
    pub data_size: u64,
    /// The `$DATA` run list as `(start_lcn, cluster_count)` pairs.
    pub data_runs: Vec<(u64, u64)>,
}

/// Apply the update sequence array (fixup) to a raw MFT record in place.
///
/// NTFS overwrites the last two bytes of every sector with a sequence number;
/// the originals live in the update sequence array. Returns `false` if the
/// record is malformed or the sequence numbers do not match.
pub fn apply_fixups(record: &mut [u8], sector_size: usize) -> bool {
    if record.len() < 0x30 || sector_size == 0 {
        return false;
    }
    let usa_off = u16::from_le_bytes([record[0x04], record[0x05]]) as usize;
    let usa_count = u16::from_le_bytes([record[0x06], record[0x07]]) as usize;
    if usa_count < 2 || usa_off + usa_count * 2 > record.len() {
        return false;
    }
    let usn = u16::from_le_bytes([record[usa_off], record[usa_off + 1]]);
    for i in 1..usa_count {
        let end = i * sector_size;
        // `sector_size` comes from the volume's boot sector, and `end - 2` below
        // underflows if it is smaller than two bytes. Guard it here rather than
        // relying on the caller: a one-byte sector is nonsense, but it is only
        // rejected as zero today, and `parse` accepts any other value.
        if end < 2 || end > record.len() {
            return false;
        }
        let found = u16::from_le_bytes([record[end - 2], record[end - 1]]);
        if found != usn {
            return false;
        }
        let orig = u16::from_le_bytes([record[usa_off + i * 2], record[usa_off + i * 2 + 1]]);
        record[end - 2..end].copy_from_slice(&orig.to_le_bytes());
    }
    true
}

/// Parse an MFT record. The record must already have had its fixups applied.
pub fn parse_record(bytes: &[u8], number: u64) -> Option<MftRecord> {
    if bytes.len() < 0x30 || &bytes[0..4] != b"FILE" {
        return None;
    }
    let flags = u16::from_le_bytes([bytes[0x16], bytes[0x17]]);
    let in_use = flags & 0x0001 != 0;
    let is_dir = flags & 0x0002 != 0;
    let attrs_off = u16::from_le_bytes([bytes[0x14], bytes[0x15]]) as usize;
    let used = u32::from_le_bytes([bytes[0x18], bytes[0x19], bytes[0x1A], bytes[0x1B]]) as usize;
    let end = used.min(bytes.len());

    let mut file_name: Option<FileName> = None;
    let mut mtime = 0i64;
    let mut data_size = 0u64;
    let mut data_runs = Vec::new();

    let mut off = attrs_off;
    while off + 8 <= end {
        let atype = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        if atype == ATTR_END {
            break;
        }
        let alen = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
        // An attribute is at least `ATTR_HEADER_LEN` bytes long. Requiring only
        // `alen >= 8` accepts an attribute that ends exactly on `end` and then
        // reads the header fields below past the end of the record: an 8-byte
        // attribute filling the last bytes of a record reads `bytes[end]`, which
        // is out of bounds and panics the indexing thread.
        if alen < ATTR_HEADER_LEN || off + alen > end {
            break;
        }
        let non_resident = bytes[off + 8] != 0;

        if atype == ATTR_STANDARD_INFORMATION && !non_resident {
            if let Some(value) = resident_value(bytes, off, alen) {
                if value.len() >= 0x10 {
                    let ticks = u64::from_le_bytes(value[0x08..0x10].try_into().unwrap());
                    mtime = ntfs_to_unix(ticks);
                }
            }
        } else if atype == ATTR_FILE_NAME && !non_resident {
            if let Some(value) = resident_value(bytes, off, alen) {
                if let Some(f) = parse_file_name(value) {
                    // Prefer a Win32/POSIX name over the DOS 8.3 alias, which
                    // may carry a zero size.
                    let replace = match &file_name {
                        None => true,
                        Some(existing) => existing.namespace == 2 && f.namespace != 2,
                    };
                    if replace {
                        file_name = Some(f);
                    }
                }
            }
        } else if atype == ATTR_DATA {
            // Only the unnamed `$DATA` stream is the file's contents; named
            // streams (e.g. `Zone.Identifier`) must not override its size. The
            // name length at +9 sits inside the header, so it is in bounds now
            // that `alen >= ATTR_HEADER_LEN` is enforced above.
            if bytes[off + 9] != 0 {
                off += alen;
                continue;
            }
            if non_resident {
                // The header fields are only read inside the attribute's
                // declared extent: `alen >= 0x38` guarantees `data_size`
                // (+0x30) and `run_off` (+0x20) sit within the attribute, so a
                // malformed short attribute inside a record with slack cannot
                // make the parsed size/runs depend on adjacent record bytes
                // (issue 166). The resident path has the analogous
                // `voff + vlen > alen` bound in `resident_value`.
                if alen >= 0x38 && off + 0x38 <= end {
                    data_size =
                        u64::from_le_bytes(bytes[off + 0x30..off + 0x38].try_into().unwrap());
                    let run_off =
                        u16::from_le_bytes([bytes[off + 0x20], bytes[off + 0x21]]) as usize;
                    if run_off >= 0x40 && off + run_off < off + alen {
                        data_runs = parse_data_runs(&bytes[off + run_off..off + alen])?;
                    }
                }
            } else if let Some(value) = resident_value(bytes, off, alen) {
                data_size = value.len() as u64;
            }
        }

        off += alen;
    }

    Some(MftRecord {
        number,
        in_use,
        is_dir,
        file_name,
        mtime,
        data_size,
        data_runs,
    })
}

/// Parse the `$VOLUME_INFORMATION` flags from a `$Volume` MFT record (record 3)
/// whose fixups have already been applied.
///
/// The flags live in the resident attribute value at offset 8 (after the
/// 8-byte reserved field and the major/minor version bytes). Bit
/// [`VOLUME_DIRTY`] means Windows did not unmount the volume cleanly — the
/// state in which the kernel `ntfs3` driver replays the journal on mount.
pub fn parse_volume_flags(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 0x30 || &bytes[0..4] != b"FILE" {
        return None;
    }
    let attrs_off = u16::from_le_bytes([bytes[0x14], bytes[0x15]]) as usize;
    let used = u32::from_le_bytes([bytes[0x18], bytes[0x19], bytes[0x1A], bytes[0x1B]]) as usize;
    let end = used.min(bytes.len());

    let mut off = attrs_off;
    while off + 8 <= end {
        let atype = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        if atype == ATTR_END {
            break;
        }
        let alen = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
        if alen < ATTR_HEADER_LEN || off + alen > end {
            break;
        }
        let non_resident = bytes[off + 8] != 0;
        if atype == ATTR_VOLUME_INFORMATION && !non_resident {
            if let Some(value) = resident_value(bytes, off, alen) {
                if value.len() >= 10 {
                    return Some(u16::from_le_bytes([value[8], value[9]]));
                }
            }
        }
        off += alen;
    }
    None
}

/// The resident attribute value at `off`, or `None` if the bounds are invalid.
fn resident_value(bytes: &[u8], off: usize, alen: usize) -> Option<&[u8]> {
    if off + 0x18 > bytes.len() {
        return None;
    }
    let vlen = u32::from_le_bytes(bytes[off + 0x10..off + 0x14].try_into().unwrap()) as usize;
    let voff = u16::from_le_bytes([bytes[off + 0x14], bytes[off + 0x15]]) as usize;
    if voff < 0x18 || voff + vlen > alen || off + voff + vlen > bytes.len() {
        return None;
    }
    Some(&bytes[off + voff..off + voff + vlen])
}

/// Parse a `$FILE_NAME` attribute value.
pub fn parse_file_name(value: &[u8]) -> Option<FileName> {
    if value.len() < 0x42 {
        return None;
    }
    let parent = u64::from_le_bytes(value[0..8].try_into().unwrap()) & 0x0000_FFFF_FFFF_FFFF;
    let mtime = u64::from_le_bytes(value[0x10..0x18].try_into().unwrap());
    let real_size = u64::from_le_bytes(value[0x30..0x38].try_into().unwrap());
    let flags = u32::from_le_bytes(value[0x38..0x3C].try_into().unwrap());
    let name_len = value[0x40] as usize;
    let name_end = 0x42 + name_len * 2;
    if name_end > value.len() {
        return None;
    }
    let utf16: Vec<u16> = (0..name_len)
        .map(|i| u16::from_le_bytes([value[0x42 + i * 2], value[0x43 + i * 2]]))
        .collect();
    let name = String::from_utf16(&utf16).ok()?;
    Some(FileName {
        parent,
        name,
        mtime: ntfs_to_unix(mtime),
        real_size,
        is_dir: flags & 0x1000_0000 != 0,
        namespace: value[0x41],
    })
}

/// Decode a non-resident attribute's data runs into `(start_lcn, cluster_count)`.
///
/// Returns `None` when a run is corrupt: a negative LCN after sign-extension, or
/// an overflowed LCN-to-bytes calculation would make the reader seek to an
/// arbitrary offset or loop forever. Zero-length runs are skipped.
pub fn parse_data_runs(bytes: &[u8]) -> Option<Vec<(u64, u64)>> {
    let mut runs = Vec::new();
    let mut i = 0usize;
    let mut prev_lcn: i64 = 0;
    while i < bytes.len() {
        let header = bytes[i];
        if header == 0 {
            break;
        }
        i += 1;
        let len_size = (header & 0x0F) as usize;
        let off_size = (header >> 4) as usize;
        if len_size == 0 || len_size > 8 || off_size > 8 || i + len_size + off_size > bytes.len() {
            return None;
        }
        let mut len = 0u64;
        for j in 0..len_size {
            len |= (bytes[i + j] as u64) << (8 * j);
        }
        i += len_size;
        let mut off = 0i64;
        for j in 0..off_size {
            off |= (bytes[i + j] as i64) << (8 * j);
        }
        // Sign-extend the offset to 64 bits.
        if off_size > 0 && off_size < 8 {
            let shift = 64 - off_size * 8;
            off = (off << shift) >> shift;
        }
        i += off_size;
        prev_lcn = prev_lcn.checked_add(off)?;
        if prev_lcn < 0 {
            return None;
        }
        if len == 0 {
            continue;
        }
        runs.push((prev_lcn as u64, len));
    }
    Some(runs)
}

/// Convert an NTFS timestamp (100 ns ticks since 1601-01-01) to Unix seconds.
pub fn ntfs_to_unix(ticks: u64) -> i64 {
    const EPOCH_DIFF: i64 = 11_644_473_600;
    (ticks / 10_000_000) as i64 - EPOCH_DIFF
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_data_runs() {
        // One run: length 8 clusters, offset +4.
        let runs = parse_data_runs(&[0x11, 0x08, 0x04, 0x00]).unwrap();
        assert_eq!(runs, vec![(4, 8)]);

        // Two runs: (4, 8) then (20, 2) via a relative offset of +16.
        let runs = parse_data_runs(&[0x11, 0x08, 0x04, 0x11, 0x02, 0x10, 0x00]).unwrap();
        assert_eq!(runs, vec![(4, 8), (20, 2)]);
    }

    #[test]
    fn decodes_negative_run_offsets() {
        // A run at LCN 100 then a sparse/backward run at LCN 90 (offset -10).
        let runs = parse_data_runs(&[0x11, 0x01, 0x64, 0x11, 0x01, 0xF6, 0x00]).unwrap();
        assert_eq!(runs, vec![(100, 1), (90, 1)]);
    }

    #[test]
    fn rejects_oversized_run_list_fields() {
        // len_size = 1, off_size = 9: the offset field would shift by 64.
        assert!(parse_data_runs(&[0x91, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());

        // len_size = 9, off_size = 1: the length field would shift by 64.
        assert!(parse_data_runs(&[0x19, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0x04, 0]).is_none());
    }

    #[test]
    fn rejects_negative_lcn_and_skips_zero_length_runs() {
        // Issue 140: a negative LCN after sign-extension must reject the whole
        // run list; a zero-length run must be skipped, not pushed as a
        // zero-byte entry that makes the MFT reader loop forever.
        let negative_lcn = [0x11, 0x01, 0xF6, 0x00];
        assert!(parse_data_runs(&negative_lcn).is_none());

        let zero_length_then_valid = [0x11, 0x00, 0x04, 0x11, 0x08, 0x02, 0x00];
        let runs = parse_data_runs(&zero_length_then_valid).unwrap();
        assert_eq!(runs, vec![(6, 8)]);
    }

    #[test]
    fn converts_ntfs_timestamps() {
        // 2023-11-14T22:13:20Z = 1700000000 Unix seconds.
        let ticks = (1_700_000_000i64 + 11_644_473_600) as u64 * 10_000_000;
        assert_eq!(ntfs_to_unix(ticks), 1_700_000_000);
    }

    #[test]
    fn parses_a_file_name_value() {
        let mut v = vec![0u8; 0x42 + 9 * 2];
        v[0..8].copy_from_slice(&5u64.to_le_bytes());
        let ticks = (1_700_000_000i64 + 11_644_473_600) as u64 * 10_000_000;
        v[0x10..0x18].copy_from_slice(&ticks.to_le_bytes());
        v[0x30..0x38].copy_from_slice(&1234u64.to_le_bytes());
        v[0x40] = 9;
        for (i, u) in "hello.txt".encode_utf16().enumerate() {
            v[0x42 + i * 2..0x44 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        let f = parse_file_name(&v).unwrap();
        assert_eq!(f.parent, 5);
        assert_eq!(f.name, "hello.txt");
        assert_eq!(f.real_size, 1234);
        assert_eq!(f.mtime, 1_700_000_000);
        assert!(!f.is_dir);
    }

    #[test]
    fn a_short_non_resident_data_attribute_does_not_read_adjacent_bytes() {
        // Regression (issue 166): a non-resident `$DATA` attribute declaring
        // `alen = 0x10` used to pass the `off + 0x38 <= end` check whenever the
        // record had slack after it, so `data_size` (+0x30) was read from
        // out-of-attribute bytes an attacker controls. The header reads must be
        // bounded by the attribute length, like the resident path is.
        let mut rec = vec![0u8; 0x80];
        rec[0..4].copy_from_slice(b"FILE");
        rec[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes()); // attrs_off
        rec[0x18..0x1C].copy_from_slice(&0x80u32.to_le_bytes()); // used == len
        rec[0x38..0x3C].copy_from_slice(&ATTR_DATA.to_le_bytes());
        rec[0x3C..0x40].copy_from_slice(&0x10u32.to_le_bytes()); // alen: header-only
        rec[0x40] = 1; // non-resident
        // Slack "adjacent record data" past the attribute (which ends at
        // 0x48): a distinctive data_size at +0x30 and a run offset at +0x20.
        rec[0x68..0x70].copy_from_slice(&0x7777u64.to_le_bytes());
        rec[0x58..0x5A].copy_from_slice(&0x40u16.to_le_bytes());
        rec[0x48..0x4C].copy_from_slice(&ATTR_END.to_le_bytes());

        let parsed = parse_record(&rec, 1).expect("record parses");
        assert_eq!(parsed.data_size, 0, "data_size read past the attribute");
        assert!(parsed.data_runs.is_empty());
    }

    #[test]
    fn an_attribute_ending_on_the_record_end_does_not_read_past_it() {
        // The only attribute is an 8-byte stub in the last eight bytes of the
        // record, so its non-resident flag would sit at `bytes[0x40]`, one past
        // the end of the buffer. Used to panic with an index-out-of-bounds.
        let mut rec = vec![0u8; 0x40];
        rec[0..4].copy_from_slice(b"FILE");
        rec[0x16..0x18].copy_from_slice(&1u16.to_le_bytes());
        rec[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        rec[0x18..0x1C].copy_from_slice(&0x40u32.to_le_bytes());
        rec[0x38..0x3C].copy_from_slice(&ATTR_DATA.to_le_bytes());
        rec[0x3C..0x40].copy_from_slice(&8u32.to_le_bytes());
        assert!(parse_record(&rec, 1).is_some());
    }

    #[test]
    fn a_truncated_data_attribute_does_not_read_its_name_length_past_the_end() {
        // As above, but the stub is nine bytes and typed `$DATA`, so the read of
        // the name length at +9 is what would run off the record.
        let mut rec = vec![0u8; 0x40];
        rec[0..4].copy_from_slice(b"FILE");
        rec[0x16..0x18].copy_from_slice(&1u16.to_le_bytes());
        rec[0x14..0x16].copy_from_slice(&0x37u16.to_le_bytes());
        rec[0x18..0x1C].copy_from_slice(&0x40u32.to_le_bytes());
        rec[0x37..0x3B].copy_from_slice(&ATTR_DATA.to_le_bytes());
        rec[0x3B..0x3F].copy_from_slice(&9u32.to_le_bytes());
        assert!(parse_record(&rec, 1).is_some());
    }

    #[test]
    fn parses_the_volume_dirty_flag() {
        // A synthetic `$Volume` record with one resident `$VOLUME_INFORMATION`
        // attribute. The flags live at value offset 8.
        fn volume_record(flags: u16) -> Vec<u8> {
            let mut rec = vec![0u8; 0x80];
            rec[0..4].copy_from_slice(b"FILE");
            rec[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
            rec[0x18..0x1C].copy_from_slice(&0x64u32.to_le_bytes());
            rec[0x38..0x3C].copy_from_slice(&ATTR_VOLUME_INFORMATION.to_le_bytes());
            rec[0x3C..0x40].copy_from_slice(&0x28u32.to_le_bytes());
            rec[0x40] = 0; // resident
            rec[0x48..0x4C].copy_from_slice(&10u32.to_le_bytes()); // value length
            rec[0x4C..0x4E].copy_from_slice(&0x18u16.to_le_bytes()); // value offset
            rec[0x58..0x5A].copy_from_slice(&flags.to_le_bytes());
            rec[0x60..0x64].copy_from_slice(&ATTR_END.to_le_bytes());
            rec
        }

        assert_eq!(
            parse_volume_flags(&volume_record(VOLUME_DIRTY)),
            Some(VOLUME_DIRTY)
        );
        assert_eq!(parse_volume_flags(&volume_record(0)), Some(0));
        // A record with no `$VOLUME_INFORMATION` attribute yields `None`.
        let mut empty = vec![0u8; 0x40];
        empty[0..4].copy_from_slice(b"FILE");
        empty[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        empty[0x18..0x1C].copy_from_slice(&0x3Cu32.to_le_bytes());
        empty[0x38..0x3C].copy_from_slice(&ATTR_END.to_le_bytes());
        assert_eq!(parse_volume_flags(&empty), None);
    }

    #[test]
    fn rejects_a_sector_size_that_would_underflow_the_fixup_offset() {
        // A one-byte sector makes the first fixup target `record[end - 2]` with
        // `end == 1`, a usize underflow. Only zero is rejected today, so the
        // guard has to live in `apply_fixups` itself.
        let mut rec = vec![0u8; 0x100];
        rec[0x04..0x06].copy_from_slice(&0x30u16.to_le_bytes());
        rec[0x06..0x08].copy_from_slice(&2u16.to_le_bytes());
        assert!(!apply_fixups(&mut rec, 1));
        assert!(!apply_fixups(&mut rec, 0));
    }
}
