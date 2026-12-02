//! NeoFS v2 (NE2) offline parser and layout validator.
//!
//! The kernel addresses blocks of 4096 bytes; the superblock is the first 512
//! bytes of block 0. Directory nodes are B-tree nodes (type 0 internal, type 1
//! leaf) and the free list lives in a chain of type-3 nodes.
//!
//! [`validate_image`] walks the whole tree and checks that directory nodes,
//! file extents and free-list nodes do not overlap, stay inside the volume and
//! partition `[0, total_blocks)` together with the reserved blocks. It is used
//! by the `validate_neofs_image` MCP tool and catches builder/runtime layout
//! corruption such as the one behind NeoDOS #792.

use std::collections::BTreeMap;

pub const BLOCK_SIZE: usize = 4096;
pub const SECTOR_SIZE: usize = 512;
pub const SUPERBLOCK_MAGIC: u32 = 0x0032_454E; // b"NE2\0"

const DIRENTRY_SIZE: usize = 128;
const NAME_MAX: usize = 48;
const INLINE_MAX: usize = 16;
const REGIONS_PER_NODE: usize = 340;
const NODE_TYPE_INTERNAL: u16 = 0;
const NODE_TYPE_LEAF: u16 = 1;
const NODE_TYPE_FREELIST: u16 = 3;
/// Hard stop for pathological images so a corrupt tree cannot hang the tool.
const MAX_NODES: usize = 1_000_000;
const MAX_ENTRIES: usize = 4_000_000;

#[derive(Debug, Clone)]
pub struct SuperblockNE2 {
    pub magic: u32,
    pub version: u32,
    pub root_lba: u64,
    pub root_version: u64,
    pub total_blocks: u64,
    pub num_used: u64,
    pub num_free: u64,
    pub freelist_lba: u64,
    pub snapshot_table_lba: u64,
    pub security_lba: u64,
    pub next_security_id: u32,
    pub root_security_id: u32,
}

#[derive(Debug, Clone)]
pub struct DirEntryV2 {
    pub name: String,
    pub mode: u16,
    pub size: u64,
    pub inline_len: u32,
    pub extent_lba: u64,
    pub extent_count: u32,
    pub security_id: u32,
}

impl DirEntryV2 {
    pub fn is_dir(&self) -> bool {
        self.mode & 0x0040 != 0
    }
}

#[derive(Debug, Clone, Default)]
pub struct LayoutReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub directories: usize,
    pub files: usize,
    pub max_depth: usize,
    pub allocated_blocks: u64,
    pub free_blocks: u64,
    pub free_regions: usize,
    pub superblock: Option<SuperblockNE2>,
}

impl LayoutReport {
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }

    /// Human-readable report for the MCP tool.
    pub fn summary(&self) -> String {
        let mut out = String::new();
        out.push_str(if self.is_valid() {
            "NeoFS v2 image: VALID\n"
        } else {
            "NeoFS v2 image: INVALID\n"
        });
        if let Some(sb) = &self.superblock {
            let mib = sb.total_blocks as f64 * BLOCK_SIZE as f64 / (1024.0 * 1024.0);
            out.push_str(&format!(
                "  version: {}  blocks: {} ({:.1} MiB)  root: {}\n",
                sb.version, sb.total_blocks, mib, sb.root_lba
            ));
            out.push_str(&format!(
                "  dirs: {}  files: {}  max depth: {}\n",
                self.directories, self.files, self.max_depth
            ));
            out.push_str(&format!(
                "  allocated: {} blocks  free: {} blocks in {} region(s)\n",
                self.allocated_blocks, self.free_blocks, self.free_regions
            ));
            out.push_str(&format!(
                "  security: table lba {}  next id {}  root id {}\n",
                sb.security_lba, sb.next_security_id, sb.root_security_id
            ));
        }
        for warning in &self.warnings {
            out.push_str(&format!("  WARN: {warning}\n"));
        }
        for error in &self.errors {
            out.push_str(&format!("  ERROR: {error}\n"));
        }
        out
    }
}

fn read_u16(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

fn read_u32(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn read_u64(data: &[u8], off: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[off..off + 8]);
    u64::from_le_bytes(bytes)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xFFFF_FFFF
}

pub fn parse_superblock(data: &[u8]) -> Option<SuperblockNE2> {
    if data.len() < SECTOR_SIZE {
        return None;
    }
    let magic = read_u32(data, 0);
    if magic != SUPERBLOCK_MAGIC {
        return None;
    }
    Some(SuperblockNE2 {
        magic,
        version: read_u32(data, 4),
        root_lba: read_u64(data, 8),
        root_version: read_u64(data, 16),
        total_blocks: read_u64(data, 32),
        num_used: read_u64(data, 40),
        num_free: read_u64(data, 48),
        freelist_lba: read_u64(data, 93),
        snapshot_table_lba: read_u64(data, 101),
        security_lba: read_u64(data, 113),
        next_security_id: read_u32(data, 121),
        root_security_id: read_u32(data, 125),
    })
}

pub fn parse_direntry(value: &[u8]) -> Option<DirEntryV2> {
    if value.len() < DIRENTRY_SIZE {
        return None;
    }
    let name_len = value[0] as usize;
    if name_len > NAME_MAX {
        return None;
    }
    let name = String::from_utf8_lossy(&value[1..1 + name_len]).to_string();
    Some(DirEntryV2 {
        name,
        mode: read_u16(value, 65),
        size: read_u64(value, 67),
        inline_len: read_u32(value, 95),
        extent_lba: read_u64(value, 99),
        extent_count: read_u32(value, 107),
        security_id: read_u32(value, 112),
    })
}

struct Allocator<'a> {
    total: u64,
    owners: BTreeMap<u64, String>,
    report: &'a mut LayoutReport,
}

impl<'a> Allocator<'a> {
    fn claim(&mut self, start: u64, len: u64, owner: &str) {
        let end = start.saturating_add(len);
        if start >= self.total || end > self.total {
            self.report.errors.push(format!(
                "{owner}: range {start}..{end} is outside the volume ({} blocks)",
                self.total
            ));
            return;
        }
        for block in start..end {
            if let Some(previous) = self.owners.get(&block) {
                self.report
                    .errors
                    .push(format!("overlap at block {block}: {previous} vs {owner}"));
            } else {
                self.owners.insert(block, owner.to_string());
            }
        }
        if len > 0 {
            self.report.allocated_blocks += len;
        }
    }
}

/// Validate the offline layout of a NE2 image.
///
/// `data` may be the raw filesystem image (what `neodev build` writes to
/// `data/neodos_image.img`). A full GPT disk image is rejected: extract
/// partition 2 first.
pub fn validate_image(data: &[u8]) -> LayoutReport {
    let mut report = LayoutReport::default();
    if data.len() >= 520 && &data[512..520] == b"EFI PART" {
        report.errors.push(
            "input is a GPT disk image; validate data/neodos_image.img or extract the NE2 \
             partition (partition 2) first"
                .to_string(),
        );
        return report;
    }
    let Some(sb) = parse_superblock(data) else {
        report
            .errors
            .push("not a NE2 image (bad magic or shorter than 512 bytes)".to_string());
        return report;
    };
    report.superblock = Some(sb.clone());

    if sb.version != 2 {
        report
            .errors
            .push(format!("unsupported NE2 version {}", sb.version));
    }
    if sb.total_blocks == 0 {
        report
            .errors
            .push("superblock declares 0 blocks".to_string());
        return report;
    }
    if sb.total_blocks > (data.len() / BLOCK_SIZE) as u64 {
        report.errors.push(format!(
            "image is truncated: {} bytes hold {} blocks, superblock declares {}",
            data.len(),
            data.len() / BLOCK_SIZE,
            sb.total_blocks
        ));
        return report;
    }
    if sb.root_lba == 0 || sb.root_lba >= sb.total_blocks {
        report
            .errors
            .push(format!("invalid root lba {}", sb.root_lba));
        return report;
    }

    let mut alloc = Allocator {
        total: sb.total_blocks,
        owners: BTreeMap::new(),
        report: &mut report,
    };
    alloc.claim(0, 1, "superblock");
    // Block 1 is the free-list head by convention; when there is no free list
    // it is simply reserved.
    if sb.freelist_lba != 1 {
        alloc.claim(1, 1, "reserved");
    }

    // Free list: chain of type-3 nodes. `next_lba` follows the region array.
    let mut free_regions: Vec<(u64, u64)> = Vec::new();
    if sb.freelist_lba != 0 {
        let mut lba = sb.freelist_lba;
        let mut seen = Vec::new();
        while lba != 0 {
            if seen.contains(&lba) {
                alloc
                    .report
                    .errors
                    .push(format!("free-list cycle at block {lba}"));
                break;
            }
            if lba >= sb.total_blocks {
                alloc
                    .report
                    .errors
                    .push(format!("free-list node {lba} is outside the volume"));
                break;
            }
            seen.push(lba);
            let node = &data[lba as usize * BLOCK_SIZE..(lba as usize + 1) * BLOCK_SIZE];
            if read_u16(node, 0) != NODE_TYPE_FREELIST {
                alloc.report.errors.push(format!(
                    "free-list node {lba} has type {} (expected 3)",
                    read_u16(node, 0)
                ));
                break;
            }
            let stored_crc = read_u32(node, 4);
            if stored_crc != 0 && stored_crc != crc32(&node[8..]) {
                alloc
                    .report
                    .errors
                    .push(format!("free-list node {lba} fails its CRC"));
            }
            alloc.claim(lba, 1, "free-list node");
            let count = read_u16(node, 2) as usize;
            if count > REGIONS_PER_NODE {
                alloc.report.errors.push(format!(
                    "free-list node {lba} declares {count} regions (max {REGIONS_PER_NODE})"
                ));
                break;
            }
            let mut off = 8;
            for _ in 0..count {
                let start = read_u64(node, off);
                let len = read_u32(node, off + 8) as u64;
                free_regions.push((start, len));
                off += 12;
            }
            lba = read_u64(node, off);
        }
    }

    // Directory tree.
    let mut visited_nodes = Vec::new();
    let mut dir_paths_seen: Vec<String> = Vec::new();
    let mut pending = vec![(sb.root_lba, "/".to_string(), 0usize)];
    let mut entries_seen = 0usize;
    while let Some((lba, path, depth)) = pending.pop() {
        if visited_nodes.len() > MAX_NODES || entries_seen > MAX_ENTRIES {
            alloc
                .report
                .errors
                .push("directory tree is too large; aborting".to_string());
            break;
        }
        if lba == 0 {
            alloc
                .report
                .warnings
                .push(format!("{path}: directory has no tree (root lba 0)"));
            continue;
        }
        if lba >= sb.total_blocks {
            alloc.report.errors.push(format!(
                "{path}: directory node {lba} is outside the volume"
            ));
            continue;
        }
        if visited_nodes.contains(&lba) {
            alloc.report.errors.push(format!(
                "{path}: directory node {lba} is reused or forms a cycle"
            ));
            continue;
        }
        visited_nodes.push(lba);
        if !dir_paths_seen.iter().any(|seen| seen == &path) {
            dir_paths_seen.push(path.clone());
            if path != "/" {
                alloc.report.directories += 1;
            }
            if depth > alloc.report.max_depth {
                alloc.report.max_depth = depth;
            }
        }
        let node = &data[lba as usize * BLOCK_SIZE..(lba as usize + 1) * BLOCK_SIZE];
        let node_type = read_u16(node, 0);
        let count = read_u16(node, 2) as usize;
        alloc.claim(lba, 1, &format!("dir node {path}"));

        let mut off = 8;
        for _ in 0..count {
            if off + 2 > BLOCK_SIZE {
                alloc
                    .report
                    .errors
                    .push(format!("{path}: entry length runs past the node"));
                break;
            }
            let key_len = read_u16(node, off) as usize;
            off += 2;
            if off + key_len + 2 > BLOCK_SIZE {
                alloc
                    .report
                    .errors
                    .push(format!("{path}: entry key runs past the node"));
                break;
            }
            off += key_len;
            let value_len = read_u16(node, off) as usize;
            off += 2;
            if off + value_len > BLOCK_SIZE {
                alloc
                    .report
                    .errors
                    .push(format!("{path}: entry value runs past the node"));
                break;
            }
            let value = &node[off..off + value_len];
            off += value_len;
            entries_seen += 1;

            match node_type {
                NODE_TYPE_INTERNAL => {
                    if value.len() < 8 {
                        alloc
                            .report
                            .errors
                            .push(format!("{path}: internal entry has no child lba"));
                        continue;
                    }
                    let child = read_u64(value, 0);
                    if child == 0 || child >= sb.total_blocks {
                        alloc
                            .report
                            .errors
                            .push(format!("{path}: invalid child lba {child}"));
                        continue;
                    }
                    pending.push((child, path.clone(), depth));
                }
                NODE_TYPE_LEAF => {
                    let Some(entry) = parse_direntry(value) else {
                        alloc
                            .report
                            .errors
                            .push(format!("{path}: malformed DirEntry"));
                        continue;
                    };
                    let child_path = if path == "/" {
                        format!("/{}", entry.name)
                    } else {
                        format!("{path}/{}", entry.name)
                    };
                    if entry.is_dir() {
                        if entry.extent_lba == 0 {
                            alloc.report.warnings.push(format!(
                                "{child_path}: empty directory (no node); created on first write"
                            ));
                        } else {
                            pending.push((entry.extent_lba, child_path, depth + 1));
                        }
                    } else {
                        report_file(&mut alloc, &entry, &child_path);
                    }
                }
                other => {
                    alloc
                        .report
                        .errors
                        .push(format!("{path}: node {lba} has unexpected type {other}"));
                }
            }
        }
    }

    // Free regions must not overlap allocated blocks or each other.
    let mut free_blocks = 0u64;
    let mut regions: Vec<(u64, u64)> = free_regions
        .iter()
        .copied()
        .filter(|(_, len)| *len > 0)
        .collect();
    regions.sort_unstable();
    for (index, &(start, len)) in regions.iter().enumerate() {
        free_blocks += len;
        let end = start.saturating_add(len);
        if start < 2 || end > sb.total_blocks {
            alloc.report.errors.push(format!(
                "free region {start}..{end} is outside the volume or touches reserved blocks"
            ));
            continue;
        }
        for block in start..end {
            if let Some(owner) = alloc.owners.get(&block) {
                alloc
                    .report
                    .errors
                    .push(format!("free region overlaps {owner} at block {block}"));
            }
        }
        if let Some(&(next_start, _)) = regions.get(index + 1)
            && end > next_start
        {
            alloc
                .report
                .errors
                .push(format!("free regions overlap at block {next_start}"));
        }
    }
    alloc.report.free_blocks = free_blocks;
    alloc.report.free_regions = regions.len();

    let accounted = alloc.owners.len() as u64 + free_blocks;
    if accounted != sb.total_blocks {
        alloc.report.errors.push(format!(
            "coverage mismatch: {} allocated + {} free = {} blocks, superblock declares {}",
            alloc.owners.len(),
            free_blocks,
            accounted,
            sb.total_blocks
        ));
    }
    let free_sum: u64 = free_regions.iter().map(|(_, len)| *len).sum();
    if sb.num_free != free_sum {
        alloc.report.warnings.push(format!(
            "superblock num_free={} but free regions sum to {}",
            sb.num_free, free_sum
        ));
    }
    if sb.num_used.saturating_add(sb.num_free) != sb.total_blocks && sb.num_used != 0 {
        alloc.report.warnings.push(format!(
            "superblock num_used={} + num_free={} != total_blocks={}",
            sb.num_used, sb.num_free, sb.total_blocks
        ));
    }
    drop(alloc);

    report
}

fn report_file(alloc: &mut Allocator<'_>, entry: &DirEntryV2, path: &str) {
    alloc.report.files += 1;
    if entry.inline_len > 0 {
        if entry.inline_len as usize > INLINE_MAX {
            alloc.report.errors.push(format!(
                "{path}: inline length {} exceeds {INLINE_MAX}",
                entry.inline_len
            ));
        }
        if entry.extent_lba != 0 || entry.extent_count != 0 {
            alloc
                .report
                .warnings
                .push(format!("{path}: inline file also declares an extent"));
        }
        return;
    }
    if entry.size == 0 {
        return;
    }
    let expected = entry.size.div_ceil(BLOCK_SIZE as u64);
    if entry.extent_count as u64 != expected {
        alloc.report.errors.push(format!(
            "{path}: size {} needs {} blocks but extent_count is {}",
            entry.size, expected, entry.extent_count
        ));
    }
    if entry.extent_lba == 0 || entry.extent_count == 0 {
        alloc.report.errors.push(format!(
            "{path}: non-inline file has no extent (size {})",
            entry.size
        ));
        return;
    }
    alloc.claim(
        entry.extent_lba,
        entry.extent_count as u64,
        &format!("file {path}"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOTAL: u64 = 16;

    fn put_u16(buf: &mut [u8], off: usize, value: u16) {
        buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }
    fn put_u32(buf: &mut [u8], off: usize, value: u32) {
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn put_u64(buf: &mut [u8], off: usize, value: u64) {
        buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn direntry(name: &str, mode: u16, size: u64, inline: &[u8], lba: u64, count: u32) -> Vec<u8> {
        let mut entry = [0u8; DIRENTRY_SIZE];
        let len = name.len().min(NAME_MAX);
        entry[0] = len as u8;
        entry[1..1 + len].copy_from_slice(&name.as_bytes()[..len]);
        entry[49..49 + inline.len().min(INLINE_MAX)]
            .copy_from_slice(&inline[..inline.len().min(INLINE_MAX)]);
        put_u16(&mut entry, 65, mode);
        put_u64(&mut entry, 67, size);
        put_u32(&mut entry, 95, inline.len() as u32);
        put_u64(&mut entry, 99, lba);
        put_u32(&mut entry, 107, count);
        entry.to_vec()
    }

    fn leaf(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut node = vec![0u8; BLOCK_SIZE];
        put_u16(&mut node, 0, NODE_TYPE_LEAF);
        put_u16(&mut node, 2, entries.len() as u16);
        let mut off = 8;
        for (key, value) in entries {
            put_u16(&mut node, off, key.len() as u16);
            off += 2;
            node[off..off + key.len()].copy_from_slice(key.as_bytes());
            off += key.len();
            put_u16(&mut node, off, value.len() as u16);
            off += 2;
            node[off..off + value.len()].copy_from_slice(value);
            off += value.len();
        }
        let crc = crc32(&node[8..]);
        put_u32(&mut node, 4, crc);
        node
    }

    fn image() -> Vec<u8> {
        let mut image = vec![0u8; TOTAL as usize * BLOCK_SIZE];
        // Root (block 2): a 2-block file at 3 and a subdirectory at 5.
        let root = leaf(&[
            ("FILE.TXT", direntry("FILE.TXT", 0x0080, 5000, &[], 3, 2)),
            ("DIR", direntry("DIR", 0x0040, 0, &[], 5, 0)),
        ]);
        image[2 * BLOCK_SIZE..3 * BLOCK_SIZE].copy_from_slice(&root);
        let sub = leaf(&[("IN.TXT", direntry("IN.TXT", 0x0080, 4, b"data", 0, 0))]);
        image[5 * BLOCK_SIZE..6 * BLOCK_SIZE].copy_from_slice(&sub);

        // Free list at block 1: [6, 16).
        let mut free = vec![0u8; BLOCK_SIZE];
        put_u16(&mut free, 0, NODE_TYPE_FREELIST);
        put_u16(&mut free, 2, 1);
        put_u64(&mut free, 8, 6);
        put_u32(&mut free, 16, 10);
        put_u64(&mut free, 20, 0);
        let crc = crc32(&free[8..]);
        put_u32(&mut free, 4, crc);
        image[BLOCK_SIZE..2 * BLOCK_SIZE].copy_from_slice(&free);

        // Superblock (block 0, first 512 bytes).
        put_u32(&mut image, 0, SUPERBLOCK_MAGIC);
        put_u32(&mut image, 4, 2);
        put_u64(&mut image, 8, 2);
        put_u64(&mut image, 16, 1);
        put_u64(&mut image, 32, TOTAL);
        put_u64(&mut image, 40, 6);
        put_u64(&mut image, 48, 10);
        put_u64(&mut image, 93, 1);
        image
    }

    #[test]
    fn valid_image_passes() {
        let report = validate_image(&image());
        assert!(report.is_valid(), "{}", report.summary());
        assert_eq!(report.directories, 1);
        assert_eq!(report.files, 2);
        assert_eq!(report.free_blocks, 10);
        assert_eq!(report.allocated_blocks, 6);
        assert!(report.summary().contains("VALID"));
    }

    #[test]
    fn overlapping_extent_is_reported() {
        let mut image = image();
        // Point FILE.TXT at the subdirectory node (block 5).
        let root_off = 2 * BLOCK_SIZE;
        let value_off = root_off + 8 + 2 + "FILE.TXT".len() + 2;
        put_u64(&mut image, value_off + 99, 5);
        let report = validate_image(&image);
        assert!(!report.is_valid());
        assert!(
            report.errors.iter().any(|error| error.contains("overlap")),
            "{}",
            report.summary()
        );
    }

    #[test]
    fn directory_cycle_is_reported() {
        let mut image = image();
        // DIR points back at the root node (block 2).
        let root_off = 2 * BLOCK_SIZE;
        let dir_value = root_off + 8 + 2 + "FILE.TXT".len() + 2 + DIRENTRY_SIZE + 2 + 3 + 2;
        put_u64(&mut image, dir_value + 99, 2);
        let report = validate_image(&image);
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("reused or forms a cycle")),
            "{}",
            report.summary()
        );
    }

    #[test]
    fn truncated_image_is_rejected() {
        let mut image = image();
        image.truncate(4 * BLOCK_SIZE);
        let report = validate_image(&image);
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("truncated")),
            "{}",
            report.summary()
        );
    }

    #[test]
    fn gpt_or_unknown_bytes_are_rejected() {
        let report = validate_image(b"not a filesystem image");
        assert!(!report.is_valid());
        assert!(report.summary().contains("INVALID"));
    }

    #[test]
    fn free_list_overlap_is_reported() {
        let mut image = image();
        // Free region starts at 2 (the root node).
        put_u64(&mut image, BLOCK_SIZE + 8, 2);
        let report = validate_image(&image);
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("free region overlaps")),
            "{}",
            report.summary()
        );
    }
}
