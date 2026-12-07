//! Minimal pure-Rust ext2 formatter for `data.img` fallback when `mke2fs` is unavailable (e.g. Windows).

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

const BLOCK_SIZE: u64 = 4096;
const BLOCKS_PER_GROUP: u32 = 32768;
const INODES_PER_GROUP: u32 = 2048;
const INODE_SIZE: u32 = 128;
const INODE_TABLE_BLOCKS: u32 = (INODES_PER_GROUP * INODE_SIZE) / (BLOCK_SIZE as u32); // 64
const EXT2_SUPER_MAGIC: u16 = 0xef53;

/// Formats `path` with a sparse `size_bytes` ext2 filesystem labeled `"data"`.
pub fn format_ext2_image(path: &Path, size_bytes: u64) -> std::io::Result<()> {
    let total_blocks = (size_bytes / BLOCK_SIZE) as u32;
    if total_blocks < 128 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "data disk too small",
        ));
    }

    let mut f = File::create(path)?;
    f.set_len(size_bytes)?;

    let num_groups = total_blocks.div_ceil(BLOCKS_PER_GROUP);
    let bgdt_blocks = ((num_groups * 32) as u64).div_ceil(BLOCK_SIZE) as u32;
    let total_inodes = num_groups * INODES_PER_GROUP;
    let mut total_free_blocks: u32 = 0;

    let mut bgdt = vec![0u8; (bgdt_blocks as usize) * (BLOCK_SIZE as usize)];

    for g in 0..num_groups {
        let group_start = g * BLOCKS_PER_GROUP;
        let group_blocks = (total_blocks - group_start).min(BLOCKS_PER_GROUP);
        let meta_start = if g == 0 { 1 + bgdt_blocks } else { group_start };
        let block_bitmap_blk = meta_start;
        let inode_bitmap_blk = meta_start + 1;
        let inode_table_blk = meta_start + 2;
        let used_meta = (inode_table_blk - group_start) + INODE_TABLE_BLOCKS;
        let root_data_used = u32::from(g == 0);
        let used_blocks = (used_meta + root_data_used).min(group_blocks);
        let free_blocks = group_blocks.saturating_sub(used_blocks);
        total_free_blocks += free_blocks;

        let used_inodes = if g == 0 { 10 } else { 0 };
        let free_inodes = INODES_PER_GROUP - used_inodes;

        // Block group descriptor (32 bytes)
        let d = (g as usize) * 32;
        bgdt[d..d + 4].copy_from_slice(&block_bitmap_blk.to_le_bytes());
        bgdt[d + 4..d + 8].copy_from_slice(&inode_bitmap_blk.to_le_bytes());
        bgdt[d + 8..d + 12].copy_from_slice(&inode_table_blk.to_le_bytes());
        bgdt[d + 12..d + 14].copy_from_slice(&(free_blocks as u16).to_le_bytes());
        bgdt[d + 14..d + 16].copy_from_slice(&(free_inodes as u16).to_le_bytes());
        bgdt[d + 16..d + 18].copy_from_slice(&(u16::from(g == 0)).to_le_bytes()); // used_dirs_count

        // Write block bitmap
        let mut bmap = vec![0u8; BLOCK_SIZE as usize];
        for b in 0..used_blocks {
            bmap[(b / 8) as usize] |= 1 << (b % 8);
        }
        // Mark bits beyond `group_blocks` as used so allocator never picks OOB blocks.
        for b in group_blocks..BLOCKS_PER_GROUP {
            bmap[(b / 8) as usize] |= 1 << (b % 8);
        }
        f.seek(SeekFrom::Start(u64::from(block_bitmap_blk) * BLOCK_SIZE))?;
        f.write_all(&bmap)?;

        // Write inode bitmap
        let mut imap = vec![0u8; BLOCK_SIZE as usize];
        for i in 0..used_inodes {
            imap[(i / 8) as usize] |= 1 << (i % 8);
        }
        for i in INODES_PER_GROUP..(BLOCK_SIZE as u32 * 8) {
            imap[(i / 8) as usize] |= 1 << (i % 8);
        }
        f.seek(SeekFrom::Start(u64::from(inode_bitmap_blk) * BLOCK_SIZE))?;
        f.write_all(&imap)?;

        if g == 0 {
            let root_data_blk = group_start + used_meta;
            // Root inode (inode 2 -> index 1, offset 128 in inode_table_blk)
            let mut inode = [0u8; INODE_SIZE as usize];
            inode[0..2].copy_from_slice(&0x41ed_u16.to_le_bytes()); // S_IFDIR | 0755
            inode[4..8].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes()); // i_size
            inode[26..28].copy_from_slice(&2_u16.to_le_bytes()); // i_links_count
            inode[28..32].copy_from_slice(&8_u32.to_le_bytes()); // i_blocks (512B sectors)
            inode[40..44].copy_from_slice(&root_data_blk.to_le_bytes()); // i_block[0]
            f.seek(SeekFrom::Start(
                u64::from(inode_table_blk) * BLOCK_SIZE + u64::from(INODE_SIZE),
            ))?;
            f.write_all(&inode)?;

            // Root directory block: `.` and `..`
            let mut dir = vec![0u8; BLOCK_SIZE as usize];
            // `.` -> inode 2, rec_len 12, name_len 1, file_type 2
            dir[0..4].copy_from_slice(&2_u32.to_le_bytes());
            dir[4..6].copy_from_slice(&12_u16.to_le_bytes());
            dir[6] = 1;
            dir[7] = 2;
            dir[8] = b'.';
            // `..` -> inode 2, rec_len 4084, name_len 2, file_type 2
            dir[12..16].copy_from_slice(&2_u32.to_le_bytes());
            dir[16..18].copy_from_slice(&4084_u16.to_le_bytes());
            dir[18] = 2;
            dir[19] = 2;
            dir[20] = b'.';
            dir[21] = b'.';
            f.seek(SeekFrom::Start(u64::from(root_data_blk) * BLOCK_SIZE))?;
            f.write_all(&dir)?;
        }
    }

    // Write BGDT at block 1
    f.seek(SeekFrom::Start(BLOCK_SIZE))?;
    f.write_all(&bgdt)?;

    // Write Superblock at byte offset 1024
    let mut sb = [0u8; 1024];
    sb[0..4].copy_from_slice(&total_inodes.to_le_bytes()); // s_inodes_count
    sb[4..8].copy_from_slice(&total_blocks.to_le_bytes()); // s_blocks_count
    sb[12..16].copy_from_slice(&total_free_blocks.to_le_bytes()); // s_free_blocks_count
    sb[16..20].copy_from_slice(&(total_inodes - 10).to_le_bytes()); // s_free_inodes_count
    sb[20..24].copy_from_slice(&0_u32.to_le_bytes()); // s_first_data_block (0 for 4K)
    sb[24..28].copy_from_slice(&2_u32.to_le_bytes()); // s_log_block_size (4096)
    sb[28..32].copy_from_slice(&2_u32.to_le_bytes()); // s_log_frag_size
    sb[32..36].copy_from_slice(&BLOCKS_PER_GROUP.to_le_bytes()); // s_blocks_per_group
    sb[36..40].copy_from_slice(&BLOCKS_PER_GROUP.to_le_bytes()); // s_frags_per_group
    sb[40..44].copy_from_slice(&INODES_PER_GROUP.to_le_bytes()); // s_inodes_per_group
    sb[52..54].copy_from_slice(&0xffff_u16.to_le_bytes()); // s_max_mnt_count
    sb[56..58].copy_from_slice(&EXT2_SUPER_MAGIC.to_le_bytes()); // s_magic
    sb[58..60].copy_from_slice(&1_u16.to_le_bytes()); // s_state (EXT2_VALID_FS)
    sb[60..62].copy_from_slice(&1_u16.to_le_bytes()); // s_errors (continue)
    sb[76..80].copy_from_slice(&1_u32.to_le_bytes()); // s_rev_level (DYNAMIC_REV)
    sb[84..88].copy_from_slice(&11_u32.to_le_bytes()); // s_first_ino
    sb[88..90].copy_from_slice(&(INODE_SIZE as u16).to_le_bytes()); // s_inode_size
    sb[96..100].copy_from_slice(&0x0002_u32.to_le_bytes()); // s_feature_incompat (FILETYPE)
    sb[120..124].copy_from_slice(b"data"); // s_volume_name
    f.seek(SeekFrom::Start(1024))?;
    f.write_all(&sb)?;
    f.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_valid_ext2_superblock_and_root_dir() {
        let tmp = std::env::temp_dir().join("amulator-ext2-test.img");
        let _ = std::fs::remove_file(&tmp);
        format_ext2_image(&tmp, 64 * 1024 * 1024).unwrap();
        let data = std::fs::read(&tmp).unwrap();
        assert_eq!(data.len(), 64 * 1024 * 1024);
        assert_eq!(
            u16::from_le_bytes([data[1024 + 56], data[1024 + 57]]),
            0xef53
        );
        assert_eq!(&data[1024 + 120..1024 + 124], b"data");
        let _ = std::fs::remove_file(&tmp);
    }
}
