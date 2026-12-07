//! Snapshot RAM (sparse `mmap` + optional `zstd`), APFS `clonefile()`, SHA-256 disk checks,
//! and vCPU/VMM section codecs.

#[cfg(target_os = "macos")]
use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::fs::File;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::Path;

use amulator_devices::snapshot::{
    crc32, Result as SnapResult, SnapshotError, SnapshotReader, SnapshotWriter, MAX_RAM_BYTES,
};
use amulator_hv::{SegmentReg, VcpuSnapshot};

use crate::memory::GuestMemory;

pub const RAM_MAGIC: &[u8; 8] = b"AMRAM001";
pub const RAM_VERSION: u32 = 1;
pub const PAGE_SIZE: usize = 4096;
const RAM_HEADER_LEN: usize = 40;

#[cfg(target_os = "macos")]
extern "C" {
    fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> c_int;
    fn CC_SHA256_Init(c: *mut CCSha256Ctx) -> c_int;
    fn CC_SHA256_Update(c: *mut CCSha256Ctx, data: *const c_void, len: u32) -> c_int;
    fn CC_SHA256_Final(md: *mut u8, c: *mut CCSha256Ctx) -> c_int;

    fn ZSTD_compressBound(src_size: usize) -> usize;
    fn ZSTD_compress(
        dst: *mut c_void,
        dst_capacity: usize,
        src: *const c_void,
        src_size: usize,
        compression_level: c_int,
    ) -> usize;
    fn ZSTD_getFrameContentSize(src: *const c_void, src_size: usize) -> u64;
    fn ZSTD_decompress(
        dst: *mut c_void,
        dst_capacity: usize,
        src: *const c_void,
        compressed_size: usize,
    ) -> usize;
    fn ZSTD_isError(code: usize) -> c_uint;
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct CCSha256Ctx {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

#[cfg(not(target_os = "macos"))]
fn read_at_compat(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
}

#[cfg(not(target_os = "macos"))]
fn write_all_at_compat(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let _ = (&mut buf, &mut offset);
        file.write_all_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = file.seek_write(buf, offset)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            buf = &buf[n..];
            offset += n as u64;
        }
        Ok(())
    }
}

/// Computes a cryptographic SHA-256 commitment of `path` using parallel chunk hashing
/// across host CPU cores (up to 8 threads) so large base images verify in <1 s.
pub fn sha256_file(path: &Path) -> SnapResult<[u8; 32]> {
    let file = File::open(path)
        .map_err(|e| SnapshotError::InvalidData(format!("open {} failed: {e}", path.display())))?;
    let total_len = file
        .metadata()
        .map_err(|e| SnapshotError::InvalidData(format!("stat {} failed: {e}", path.display())))?
        .len();
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    if total_len < 16 * 1024 * 1024 || workers == 1 {
        return sha256_range(&file, 0, total_len);
    }

    let chunk_size = total_len.div_ceil(workers as u64);
    let results: Vec<SnapResult<[u8; 32]>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for i in 0..workers {
            let start = (i as u64) * chunk_size;
            if start >= total_len {
                break;
            }
            let len = (total_len - start).min(chunk_size);
            let f_ref = &file;
            handles.push(s.spawn(move || sha256_range(f_ref, start, len)));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    #[cfg(target_os = "macos")]
    {
        let mut ctx = std::mem::MaybeUninit::<CCSha256Ctx>::uninit();
        // SAFETY: `ctx` is an out-pointer initialized by `CC_SHA256_Init`.
        unsafe { CC_SHA256_Init(ctx.as_mut_ptr()) };
        let mut ctx = unsafe { ctx.assume_init() };
        for res in results {
            let h = res?;
            // SAFETY: `ctx` is initialized and `h` is 32 bytes.
            unsafe { CC_SHA256_Update(&mut ctx, h.as_ptr().cast::<c_void>(), 32) };
        }
        let mut digest = [0u8; 32];
        // SAFETY: `digest` is 32 bytes and `ctx` is initialized.
        unsafe { CC_SHA256_Final(digest.as_mut_ptr(), &mut ctx) };
        Ok(digest)
    }
    #[cfg(not(target_os = "macos"))]
    {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        for res in results {
            hasher.update(res?);
        }
        Ok(hasher.finalize().into())
    }
}

fn sha256_sidecar_path(path: &Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".amulator-sha256");
    std::path::PathBuf::from(os)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn decode_hex_32(s: &str) -> Option<[u8; 32]> {
    let bytes = s.trim().as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = (chunk[0] as char).to_digit(16)? as u8;
        let lo = (chunk[1] as char).to_digit(16)? as u8;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

/// Returns the SHA-256 digest of `path`, using a sidecar cache keyed by canonical path,
/// byte length, and modification time unless `force_verify` is `true`.
pub fn sha256_file_cached(path: &Path, force_verify: bool) -> SnapResult<[u8; 32]> {
    let meta = std::fs::metadata(path)
        .map_err(|e| SnapshotError::InvalidData(format!("stat {} failed: {e}", path.display())))?;
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0_u128, |d| d.as_nanos());
    let key_path = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let sidecar = sha256_sidecar_path(path);

    if !force_verify {
        if let Ok(text) = std::fs::read_to_string(&sidecar) {
            let mut lines = text.lines();
            if let (Some(l_size), Some(l_mtime), Some(l_hash), Some(l_path)) =
                (lines.next(), lines.next(), lines.next(), lines.next())
            {
                if l_size.parse::<u64>().ok() == Some(size)
                    && l_mtime.parse::<u128>().ok() == Some(mtime_ns)
                    && l_path == key_path
                {
                    if let Some(digest) = decode_hex_32(l_hash) {
                        return Ok(digest);
                    }
                }
            }
        }
    }

    let digest = sha256_file(path)?;
    let content = format!("{size}\n{mtime_ns}\n{}\n{key_path}\n", encode_hex(&digest));
    let _ = std::fs::write(&sidecar, content);
    Ok(digest)
}

#[cfg(target_os = "macos")]
fn sha256_range(file: &File, start: u64, len: u64) -> SnapResult<[u8; 32]> {
    use std::os::unix::fs::FileExt;
    let mut ctx = std::mem::MaybeUninit::<CCSha256Ctx>::uninit();
    // SAFETY: `ctx` is an out-pointer initialized by `CC_SHA256_Init`.
    unsafe { CC_SHA256_Init(ctx.as_mut_ptr()) };
    let mut ctx = unsafe { ctx.assume_init() };

    let mut buf = vec![0u8; 1024 * 1024];
    let mut off = start;
    let end = start + len;
    while off < end {
        let want = ((end - off) as usize).min(buf.len());
        let n = file
            .read_at(&mut buf[..want], off)
            .map_err(|e| SnapshotError::InvalidData(format!("read_at failed: {e}")))?;
        if n == 0 {
            break;
        }
        // SAFETY: `ctx` is initialized and `&buf[..n]` is valid for `n` bytes.
        unsafe { CC_SHA256_Update(&mut ctx, buf.as_ptr().cast::<c_void>(), n as u32) };
        off += n as u64;
    }
    let mut digest = [0u8; 32];
    // SAFETY: `digest` is 32 bytes and `ctx` is initialized.
    unsafe { CC_SHA256_Final(digest.as_mut_ptr(), &mut ctx) };
    Ok(digest)
}

#[cfg(not(target_os = "macos"))]
fn sha256_range(file: &File, start: u64, len: u64) -> SnapResult<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut off = start;
    let end = start + len;
    while off < end {
        let want = ((end - off) as usize).min(buf.len());
        let n = read_at_compat(file, &mut buf[..want], off)
            .map_err(|e| SnapshotError::InvalidData(format!("read_at failed: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        off += n as u64;
    }
    Ok(hasher.finalize().into())
}

/// Clones `src` to `dst` using APFS `clonefile()` (copy-on-write, O(1) metadata),
/// falling back to `std::fs::copy` on non-APFS or cross-volume targets.
pub fn clone_or_copy_disk(src: &Path, dst: &Path) -> SnapResult<()> {
    let _ = std::fs::remove_file(dst);
    #[cfg(target_os = "macos")]
    {
        let c_src = CString::new(src.as_os_str().as_encoded_bytes())
            .map_err(|_| SnapshotError::InvalidData("disk path contains NUL".into()))?;
        let c_dst = CString::new(dst.as_os_str().as_encoded_bytes())
            .map_err(|_| SnapshotError::InvalidData("disk clone path contains NUL".into()))?;
        // SAFETY: `c_src` and `c_dst` are valid NUL-terminated paths.
        let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EXDEV)) {
            return Err(SnapshotError::InvalidData(format!(
                "clonefile({} -> {}) failed: {err}",
                src.display(),
                dst.display()
            )));
        }
    }
    std::fs::copy(src, dst)
        .map_err(|e| SnapshotError::InvalidData(format!("disk copy failed: {e}")))?;
    Ok(())
}

fn is_zero_page(page: &[u8]) -> bool {
    page.as_chunks::<8>().0.iter().all(|c| *c == [0u8; 8])
}

/// Locates `(region_ptr, offset_within_region)` for a concatenated logical PFN.
fn region_page_ptr(regions: &[(*const u8, u64, usize)], pfn: u64) -> Option<(*const u8, usize)> {
    let mut off = (pfn as usize).checked_mul(PAGE_SIZE)?;
    for &(ptr, _gpa, len) in regions {
        if off < len {
            return Some((ptr, off));
        }
        off -= len;
    }
    None
}

/// Builds the sparse `AMRAM001` byte stream in memory or writes it directly to `ram.bin` / `ram.zst`.
pub fn save_sparse_ram(mem: &GuestMemory, dir: &Path, use_zstd: bool) -> SnapResult<()> {
    let ram_size = mem.size();
    if ram_size == 0 || !ram_size.is_multiple_of(PAGE_SIZE) || (ram_size as u64) > MAX_RAM_BYTES {
        return Err(SnapshotError::InvalidBounds("invalid guest RAM size"));
    }
    let regions = mem.regions();
    let total_region_bytes: usize = regions.iter().map(|r| r.2).sum();
    if total_region_bytes != ram_size {
        return Err(SnapshotError::InvalidBounds("RAM region sum mismatch"));
    }

    let mut pfns: Vec<u64> = Vec::new();
    let mut pfn_base = 0u64;
    for &(ptr, _gpa, len) in &regions {
        if len == 0 || !len.is_multiple_of(PAGE_SIZE) {
            return Err(SnapshotError::InvalidBounds("unaligned RAM region"));
        }
        // SAFETY: `ptr` points to `len` valid bytes of guest RAM while VM is paused.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        let pages = len / PAGE_SIZE;
        for pfn in 0..pages {
            let off = pfn * PAGE_SIZE;
            if !is_zero_page(&slice[off..off + PAGE_SIZE]) {
                pfns.push(pfn_base + pfn as u64);
            }
        }
        pfn_base += pages as u64;
    }

    let mut index_bytes = Vec::with_capacity(pfns.len() * 8);
    for &pfn in &pfns {
        index_bytes.extend_from_slice(&pfn.to_le_bytes());
    }
    let index_crc = crc32(&index_bytes);
    let raw_header_and_index = RAM_HEADER_LEN + index_bytes.len();
    let data_offset = raw_header_and_index.div_ceil(PAGE_SIZE) * PAGE_SIZE;
    let _pad_len = data_offset - raw_header_and_index;

    let mut header = [0u8; RAM_HEADER_LEN];
    header[0..8].copy_from_slice(RAM_MAGIC);
    header[8..12].copy_from_slice(&RAM_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    header[16..24].copy_from_slice(&(ram_size as u64).to_le_bytes());
    header[24..32].copy_from_slice(&(pfns.len() as u64).to_le_bytes());
    header[32..36].copy_from_slice(&index_crc.to_le_bytes());
    header[36..40].copy_from_slice(&(data_offset as u32).to_le_bytes());

    if !use_zstd {
        let path = dir.join("ram.bin");
        let f = File::create(&path)
            .map_err(|e| SnapshotError::InvalidData(format!("create ram.bin: {e}")))?;
        f.set_len(ram_size as u64)
            .map_err(|e| SnapshotError::InvalidData(format!("truncate ram.bin: {e}")))?;
        let mut i = 0usize;
        while i < pfns.len() {
            let start_pfn = pfns[i];
            let Some((ptr, reg_off)) = region_page_ptr(&regions, start_pfn) else {
                return Err(SnapshotError::InvalidBounds("PFN out of RAM regions"));
            };
            let mut run = 1usize;
            while i + run < pfns.len() && pfns[i + run] == start_pfn + run as u64 {
                let Some((next_ptr, _)) = region_page_ptr(&regions, start_pfn + run as u64) else {
                    break;
                };
                if next_ptr != ptr {
                    break;
                }
                run += 1;
            }
            // SAFETY: `ptr + reg_off` is within the same contiguous region for `run * PAGE_SIZE` bytes.
            let slice = unsafe { std::slice::from_raw_parts(ptr.add(reg_off), run * PAGE_SIZE) };
            let file_off = start_pfn * (PAGE_SIZE as u64);
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::fs::FileExt;
                f.write_all_at(slice, file_off)
                    .map_err(|e| SnapshotError::InvalidData(format!("write ram.bin run: {e}")))?;
            }
            #[cfg(not(target_os = "macos"))]
            write_all_at_compat(&f, slice, file_off)
                .map_err(|e| SnapshotError::InvalidData(format!("write ram.bin run: {e}")))?;
            i += run;
        }
        return Ok(());
    }

    let total_raw = data_offset + pfns.len() * PAGE_SIZE;
    let mut raw = Vec::with_capacity(total_raw);
    raw.extend_from_slice(&header);
    raw.extend_from_slice(&index_bytes);
    raw.resize(data_offset, 0);
    for &pfn in &pfns {
        let Some((ptr, reg_off)) = region_page_ptr(&regions, pfn) else {
            return Err(SnapshotError::InvalidBounds("PFN out of RAM regions"));
        };
        // SAFETY: `ptr + reg_off` is valid for `PAGE_SIZE` bytes.
        let page = unsafe { std::slice::from_raw_parts(ptr.add(reg_off), PAGE_SIZE) };
        raw.extend_from_slice(page);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = raw;
        Err(SnapshotError::InvalidData(
            "zstd RAM snapshot unsupported on this platform".into(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `ZSTD_compressBound` computes worst-case compressed size for `raw.len()`.
        let bound = unsafe { ZSTD_compressBound(raw.len()) };
        let mut compressed = vec![0u8; bound];
        // SAFETY: `compressed` has `bound` bytes and `raw` has `raw.len()` bytes.
        let csize = unsafe {
            ZSTD_compress(
                compressed.as_mut_ptr().cast::<c_void>(),
                compressed.len(),
                raw.as_ptr().cast::<c_void>(),
                raw.len(),
                3,
            )
        };
        // SAFETY: `ZSTD_isError` checks the return code from `ZSTD_compress`.
        if unsafe { ZSTD_isError(csize) } != 0 {
            return Err(SnapshotError::InvalidData("zstd compression failed".into()));
        }
        compressed.truncate(csize);
        std::fs::write(dir.join("ram.zst"), &compressed)
            .map_err(|e| SnapshotError::InvalidData(format!("write ram.zst: {e}")))?;
        Ok(())
    }
}

struct ParsedRamHeader {
    ram_size: u64,
    nonzero_pages: usize,
    data_offset: usize,
    pfns: Vec<u64>,
}

fn parse_and_validate_ram_header(
    buf: &[u8],
    expected_ram_size: usize,
) -> SnapResult<ParsedRamHeader> {
    if buf.len() < RAM_HEADER_LEN {
        return Err(SnapshotError::InvalidBounds("ram header truncated"));
    }
    if &buf[0..8] != RAM_MAGIC {
        return Err(SnapshotError::BadMagic);
    }
    let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    if version != RAM_VERSION {
        return Err(SnapshotError::UnsupportedVersion {
            expected: RAM_VERSION,
            got: version,
        });
    }
    let page_size = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
    if page_size != PAGE_SIZE {
        return Err(SnapshotError::InvalidBounds("unsupported RAM page_size"));
    }
    let ram_size = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    if ram_size != expected_ram_size as u64 || ram_size > MAX_RAM_BYTES {
        return Err(SnapshotError::InvalidBounds("RAM size mismatch"));
    }
    let nonzero_pages_u64 = u64::from_le_bytes(buf[24..32].try_into().unwrap());
    let total_pages = ram_size / PAGE_SIZE as u64;
    if nonzero_pages_u64 > total_pages {
        return Err(SnapshotError::InvalidBounds("nonzero_pages > total_pages"));
    }
    let nonzero_pages = nonzero_pages_u64 as usize;
    let expected_crc = u32::from_le_bytes(buf[32..36].try_into().unwrap());
    let data_offset = u32::from_le_bytes(buf[36..40].try_into().unwrap()) as usize;
    let index_end = RAM_HEADER_LEN + nonzero_pages * 8;
    if data_offset < index_end || !data_offset.is_multiple_of(PAGE_SIZE) {
        return Err(SnapshotError::InvalidBounds("invalid RAM data_offset"));
    }
    if buf.len() < data_offset {
        return Err(SnapshotError::InvalidBounds("truncated RAM index"));
    }
    let index_slice = &buf[RAM_HEADER_LEN..index_end];
    let got_crc = crc32(index_slice);
    if got_crc != expected_crc {
        return Err(SnapshotError::ChecksumMismatch {
            what: "RAM PFN index",
            expected: expected_crc,
            got: got_crc,
        });
    }
    let mut pfns = Vec::with_capacity(nonzero_pages);
    let mut prev: Option<u64> = None;
    for chunk in index_slice.as_chunks::<8>().0 {
        let pfn = u64::from_le_bytes(*chunk);
        if pfn >= total_pages {
            return Err(SnapshotError::InvalidBounds("PFN out of RAM bounds"));
        }
        if let Some(p) = prev {
            if pfn <= p {
                return Err(SnapshotError::InvalidBounds("PFNs not strictly increasing"));
            }
        }
        prev = Some(pfn);
        pfns.push(pfn);
    }
    Ok(ParsedRamHeader {
        ram_size,
        nonzero_pages,
        data_offset,
        pfns,
    })
}

/// Restores guest RAM from `ram.bin` (lazy `mmap(MAP_PRIVATE | MAP_FIXED)`) or `ram.zst`.
pub fn restore_sparse_ram(mem: &GuestMemory, dir: &Path, use_zstd: bool) -> SnapResult<()> {
    let regions = mem.regions();
    let total_region_bytes: usize = regions.iter().map(|r| r.2).sum();
    if total_region_bytes != mem.size() {
        return Err(SnapshotError::InvalidBounds("RAM region sum mismatch"));
    }
    if !use_zstd {
        let path = dir.join("ram.bin");
        let f = File::open(&path)
            .map_err(|e| SnapshotError::InvalidData(format!("open ram.bin: {e}")))?;
        let file_len = f
            .metadata()
            .map_err(|e| SnapshotError::InvalidData(format!("stat ram.bin: {e}")))?
            .len();
        if file_len != mem.size() as u64 {
            return Err(SnapshotError::InvalidBounds("ram.bin size mismatch"));
        }
        let mut file_off = 0u64;
        let mut prefetch_regions = Vec::with_capacity(regions.len());
        for &(ptr, _gpa, len) in &regions {
            if len == 0 || !len.is_multiple_of(PAGE_SIZE) {
                return Err(SnapshotError::InvalidBounds("unaligned RAM region"));
            }
            let end_off = file_off
                .checked_add(len as u64)
                .ok_or(SnapshotError::InvalidBounds(
                    "ram.bin region offset overflow",
                ))?;
            if end_off > file_len {
                return Err(SnapshotError::InvalidBounds("ram.bin region exceeds file"));
            }
            #[cfg(unix)]
            {
                // SAFETY: `ptr` is page-aligned for `len` bytes inside `GuestMemory`,
                // and `file_off + len <= file_len`. `MAP_PRIVATE | MAP_FIXED` maps lazily.
                let mapped = unsafe {
                    libc::mmap(
                        ptr as *mut c_void,
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_FIXED,
                        f.as_raw_fd(),
                        file_off as libc::off_t,
                    )
                };
                if mapped == libc::MAP_FAILED {
                    return Err(SnapshotError::InvalidData(format!(
                        "mmap(MAP_FIXED) failed: {}",
                        std::io::Error::last_os_error()
                    )));
                }
            }
            #[cfg(not(unix))]
            {
                // SAFETY: `ptr` is writable for `len` bytes inside `GuestMemory`.
                let dst = unsafe { std::slice::from_raw_parts_mut(ptr as *mut u8, len) };
                let mut pos = 0usize;
                while pos < len {
                    let n = read_at_compat(&f, &mut dst[pos..], file_off + pos as u64)
                        .map_err(|e| SnapshotError::InvalidData(format!("read ram.bin: {e}")))?;
                    if n == 0 {
                        break;
                    }
                    pos += n;
                }
            }
            prefetch_regions.push((ptr as usize, len));
            file_off = end_off;
        }
        // Background page-cache prefetch of `ram.bin` via `MADV_WILLNEED` while the guest runs.
        #[cfg(unix)]
        let _ = std::thread::Builder::new()
            .name("amulator-ram-prefetch".to_string())
            .spawn(move || {
                let _keep_fd = f;
                let chunk = 16 * 1024 * 1024;
                for (addr_usize, len) in prefetch_regions {
                    let mut off = 0usize;
                    while off < len {
                        let n = (len - off).min(chunk);
                        // SAFETY: `addr_usize + off` is within the `MAP_PRIVATE` guest RAM mapping
                        // for `n` bytes; `MADV_WILLNEED` is a non-destructive kernel hint.
                        unsafe {
                            libc::madvise(
                                (addr_usize + off) as *mut c_void,
                                n,
                                libc::MADV_WILLNEED,
                            );
                        }
                        off += n;
                    }
                }
            });
        #[cfg(not(unix))]
        let _ = prefetch_regions;
        return Ok(());
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (dir, mem);
        Err(SnapshotError::InvalidData(
            "zstd RAM snapshot unsupported on this platform".into(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let compressed = std::fs::read(dir.join("ram.zst"))
            .map_err(|e| SnapshotError::InvalidData(format!("read ram.zst: {e}")))?;
        // SAFETY: `compressed` is a valid byte slice.
        let decomp_size = unsafe {
            ZSTD_getFrameContentSize(compressed.as_ptr().cast::<c_void>(), compressed.len())
        };
        let max_stream = (mem.size() as u64) + 64 * 1024 * 1024;
        if decomp_size == u64::MAX || decomp_size == u64::MAX - 1 || decomp_size > max_stream {
            return Err(SnapshotError::InvalidBounds("invalid zstd RAM frame size"));
        }
        let mut raw = vec![0u8; decomp_size as usize];
        // SAFETY: `raw` has `decomp_size` bytes and `compressed` is valid.
        let got = unsafe {
            ZSTD_decompress(
                raw.as_mut_ptr().cast::<c_void>(),
                raw.len(),
                compressed.as_ptr().cast::<c_void>(),
                compressed.len(),
            )
        };
        // SAFETY: `ZSTD_isError` checks `ZSTD_decompress` status.
        if unsafe { ZSTD_isError(got) } != 0 || got != raw.len() {
            return Err(SnapshotError::InvalidData(
                "zstd decompression failed".into(),
            ));
        }
        let parsed = parse_and_validate_ram_header(&raw, mem.size())?;
        let needed = parsed
            .data_offset
            .checked_add(parsed.nonzero_pages * PAGE_SIZE)
            .ok_or(SnapshotError::InvalidBounds("zstd RAM stream overflow"))?;
        if raw.len() < needed {
            return Err(SnapshotError::InvalidBounds("truncated zstd RAM payloads"));
        }
        let _ = parsed.ram_size;
        for (idx, &pfn) in parsed.pfns.iter().enumerate() {
            let src_off = parsed.data_offset + idx * PAGE_SIZE;
            let Some((ptr, reg_off)) = region_page_ptr(&regions, pfn) else {
                return Err(SnapshotError::InvalidBounds("zstd PFN out of RAM regions"));
            };
            // SAFETY: `ptr + reg_off` points to `PAGE_SIZE` writable bytes inside `GuestMemory`.
            let dst =
                unsafe { std::slice::from_raw_parts_mut((ptr as *mut u8).add(reg_off), PAGE_SIZE) };
            dst.copy_from_slice(&raw[src_off..src_off + PAGE_SIZE]);
        }
        Ok(())
    }
}

/// Serializes all `VcpuSnapshot`s into a `VCPU` section payload.
pub fn encode_vcpus(vcpus: &[VcpuSnapshot]) -> SnapResult<Vec<u8>> {
    let mut w = SnapshotWriter::new();
    w.write_u32(vcpus.len() as u32);
    for v in vcpus {
        for &g in &v.gprs {
            w.write_u64(g);
        }
        w.write_u64(v.cr0);
        w.write_u64(v.cr2);
        w.write_u64(v.cr3);
        w.write_u64(v.cr4);
        w.write_u64(v.cr8);
        w.write_u64(v.xcr0);
        w.write_u64(v.efer);
        w.write_u32(v.vmentry_controls);
        w.write_u64(v.idt_base);
        w.write_u32(v.idt_limit);
        w.write_u64(v.gdt_base);
        w.write_u32(v.gdt_limit);
        for s in &v.segments {
            w.write_u16(s.selector);
            w.write_u64(s.base);
            w.write_u32(s.limit);
            w.write_u32(s.access_rights);
        }
        w.write_u32(v.msrs.len() as u32);
        for &(id, val) in &v.msrs {
            w.write_u32(id);
            w.write_u64(val);
        }
        w.write_bytes(&v.fpstate)?;
        w.write_u32(v.interruptibility);
        w.write_u32(v.activity_state);
        w.write_u32(v.vmentry_irq_info);
        w.write_u64(v.guest_tsc);
    }
    Ok(w.into_vec())
}

/// Deserializes `VcpuSnapshot`s from an untrusted `VCPU` section payload.
pub fn decode_vcpus(payload: &[u8], expected_cpus: usize) -> SnapResult<Vec<VcpuSnapshot>> {
    let mut r = SnapshotReader::new(payload);
    let count = r.read_u32()? as usize;
    if count != expected_cpus || count == 0 || count > 64 {
        return Err(SnapshotError::InvalidBounds("vCPU count mismatch"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let mut gprs = [0u64; 18];
        for g in &mut gprs {
            *g = r.read_u64()?;
        }
        let cr0 = r.read_u64()?;
        let cr2 = r.read_u64()?;
        let cr3 = r.read_u64()?;
        let cr4 = r.read_u64()?;
        let cr8 = r.read_u64()?;
        let xcr0 = r.read_u64()?;
        let efer = r.read_u64()?;
        let vmentry_controls = r.read_u32()?;
        let idt_base = r.read_u64()?;
        let idt_limit = r.read_u32()?;
        let gdt_base = r.read_u64()?;
        let gdt_limit = r.read_u32()?;
        let mut segments = [SegmentReg {
            selector: 0,
            base: 0,
            limit: 0,
            access_rights: 0,
        }; 8];
        for s in &mut segments {
            s.selector = r.read_u16()?;
            s.base = r.read_u64()?;
            s.limit = r.read_u32()?;
            s.access_rights = r.read_u32()?;
        }
        let msr_count = r.read_u32()? as usize;
        if msr_count > 128 {
            return Err(SnapshotError::InvalidBounds("MSR count > 128"));
        }
        let mut msrs = Vec::with_capacity(msr_count);
        for _ in 0..msr_count {
            msrs.push((r.read_u32()?, r.read_u64()?));
        }
        let fpstate = r.read_bytes(16384)?;
        let interruptibility = r.read_u32()?;
        let activity_state = r.read_u32()?;
        let vmentry_irq_info = r.read_u32()?;
        let guest_tsc = r.read_u64()?;
        out.push(VcpuSnapshot {
            gprs,
            cr0,
            cr2,
            cr3,
            cr4,
            cr8,
            xcr0,
            efer,
            vmentry_controls,
            idt_base,
            idt_limit,
            gdt_base,
            gdt_limit,
            segments,
            msrs,
            fpstate,
            interruptibility,
            activity_state,
            vmentry_irq_info,
            guest_tsc,
        });
    }
    r.finish()?;
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmmSnapMeta {
    pub cpus: u8,
    pub transport_pci: bool,
    pub display_width: u32,
    pub display_height: u32,
    pub has_display: bool,
    pub gpu_mode: u8,
}

pub fn encode_vmm_meta(m: &VmmSnapMeta) -> Vec<u8> {
    let mut w = SnapshotWriter::new();
    w.write_u8(m.cpus);
    w.write_bool(m.transport_pci);
    w.write_u32(m.display_width);
    w.write_u32(m.display_height);
    w.write_bool(m.has_display);
    w.write_u8(m.gpu_mode);
    w.into_vec()
}

pub fn decode_vmm_meta(payload: &[u8]) -> SnapResult<VmmSnapMeta> {
    let mut r = SnapshotReader::new(payload);
    let cpus = r.read_u8()?;
    if cpus == 0 || cpus > 64 {
        return Err(SnapshotError::InvalidBounds("invalid cpu count in VMM0"));
    }
    let transport_pci = r.read_bool()?;
    let display_width = r.read_u32()?;
    let display_height = r.read_u32()?;
    let has_display = r.read_bool()?;
    let gpu_mode = r.read_u8()?;
    r.finish()?;
    Ok(VmmSnapMeta {
        cpus,
        transport_pci,
        display_width,
        display_height,
        has_display,
        gpu_mode,
    })
}

#[derive(Debug, Clone)]
pub struct DiskSnapMeta {
    pub read_only: bool,
    pub byte_len: u64,
    pub sha256: Option<[u8; 32]>,
    pub path: String,
}

pub fn encode_disk_meta(disks: &[DiskSnapMeta]) -> SnapResult<Vec<u8>> {
    let mut w = SnapshotWriter::new();
    w.write_u32(disks.len() as u32);
    for d in disks {
        w.write_bool(d.read_only);
        w.write_u64(d.byte_len);
        w.write_bool(d.sha256.is_some());
        if let Some(h) = &d.sha256 {
            w.write_raw(h);
        }
        w.write_str(&d.path)?;
    }
    Ok(w.into_vec())
}

pub fn decode_disk_meta(payload: &[u8]) -> SnapResult<Vec<DiskSnapMeta>> {
    let mut r = SnapshotReader::new(payload);
    let count = r.read_u32()? as usize;
    if count > 16 {
        return Err(SnapshotError::InvalidBounds("too many disks in DISK"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let read_only = r.read_bool()?;
        let byte_len = r.read_u64()?;
        let has_hash = r.read_bool()?;
        let sha256 = if has_hash {
            Some(r.read_raw(32)?.try_into().unwrap())
        } else {
            None
        };
        let path = r.read_str(4096)?;
        out.push(DiskSnapMeta {
            read_only,
            byte_len,
            sha256,
            path,
        });
    }
    r.finish()?;
    Ok(out)
}

pub fn encode_net_meta(forwards: &[amulator_net::PortForward]) -> Vec<u8> {
    let mut w = SnapshotWriter::new();
    w.write_u32(forwards.len() as u32);
    for f in forwards {
        w.write_bool(f.is_udp);
        w.write_u16(f.host_port);
        w.write_u16(f.guest_port);
    }
    w.into_vec()
}

pub fn decode_net_meta(payload: &[u8]) -> SnapResult<Vec<amulator_net::PortForward>> {
    let mut r = SnapshotReader::new(payload);
    let count = r.read_u32()? as usize;
    if count > 128 {
        return Err(SnapshotError::InvalidBounds(
            "too many port forwards in NET0",
        ));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(amulator_net::PortForward {
            is_udp: r.read_bool()?,
            host_port: r.read_u16()?,
            guest_port: r.read_u16()?,
        });
    }
    r.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_ram_raw_mmap_and_zstd_roundtrip_and_corruption_rejection() {
        let dir = std::env::temp_dir().join(format!("amulator_ram_snap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut mem = GuestMemory::new(256 * 1024).unwrap();
        mem.write_bytes(4096, b"page-one-data").unwrap();
        mem.write_bytes(4096 * 10, b"page-ten-data").unwrap();

        // 1. Raw sparse mmap(MAP_PRIVATE) roundtrip
        save_sparse_ram(&mem, &dir, false).unwrap();
        let mem2 = GuestMemory::new(256 * 1024).unwrap();
        restore_sparse_ram(&mem2, &dir, false).unwrap();
        let mut b1 = [0u8; 13];
        let mut b10 = [0u8; 13];
        mem2.read_bytes(4096, &mut b1).unwrap();
        mem2.read_bytes(4096 * 10, &mut b10).unwrap();
        assert_eq!(&b1, b"page-one-data");
        assert_eq!(&b10, b"page-ten-data");

        // 2. Zstd roundtrip
        #[cfg(target_os = "macos")]
        {
            save_sparse_ram(&mem, &dir, true).unwrap();
            let mem3 = GuestMemory::new(256 * 1024).unwrap();
            restore_sparse_ram(&mem3, &dir, true).unwrap();
            mem3.read_bytes(4096 * 10, &mut b10).unwrap();
            assert_eq!(&b10, b"page-ten-data");

            // 4. Truncated ram.zst rejected
            let zst_bytes = std::fs::read(dir.join("ram.zst")).unwrap();
            std::fs::write(dir.join("ram.zst"), &zst_bytes[..zst_bytes.len() / 2]).unwrap();
            assert!(restore_sparse_ram(&mem3, &dir, true).is_err());
        }
        #[cfg(not(target_os = "macos"))]
        assert!(save_sparse_ram(&mem, &dir, true).is_err());

        // 3. Truncated ram.bin rejected
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("ram.bin"))
            .unwrap();
        f.set_len(128 * 1024).unwrap();
        assert!(restore_sparse_ram(&mem2, &dir, false).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_sidecar_cache_hits_and_force_verifies() {
        let dir = std::env::temp_dir().join(format!("amulator_sha_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("base.img");
        std::fs::write(&img, b"android-base-image-bytes").unwrap();

        let h1 = sha256_file_cached(&img, false).unwrap();
        assert_eq!(h1, sha256_file(&img).unwrap());
        let sidecar = sha256_sidecar_path(&img);
        assert!(sidecar.exists());

        // Tamper sidecar hash while keeping metadata lines identical -> cache hit uses sidecar.
        let orig = std::fs::read_to_string(&sidecar).unwrap();
        let mut lines: Vec<&str> = orig.lines().collect();
        lines[2] = "0000000000000000000000000000000000000000000000000000000000000000";
        std::fs::write(&sidecar, format!("{}\n", lines.join("\n"))).unwrap();
        assert_eq!(sha256_file_cached(&img, false).unwrap(), [0u8; 32]);

        // force_verify=true recomputes real hash and refreshes sidecar.
        assert_eq!(sha256_file_cached(&img, true).unwrap(), h1);
        assert_eq!(sha256_file_cached(&img, false).unwrap(), h1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_4g_ram_snapshot_roundtrip_and_corrupt_rejection() {
        let dir = std::env::temp_dir().join(format!("amulator_split4g_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let four_gb = 4usize * 1024 * 1024 * 1024;
        let mut mem = GuestMemory::new(four_gb).unwrap();
        assert_eq!(mem.regions().len(), 2);
        mem.write_bytes(0x2000, b"low-region-data").unwrap();
        mem.write_bytes(0x1_0000_2000, b"high-region-data").unwrap();

        // Raw sparse mmap roundtrip
        save_sparse_ram(&mem, &dir, false).unwrap();
        let mem2 = GuestMemory::new(four_gb).unwrap();
        restore_sparse_ram(&mem2, &dir, false).unwrap();
        let mut low = [0u8; 15];
        let mut high = [0u8; 16];
        mem2.read_bytes(0x2000, &mut low).unwrap();
        mem2.read_bytes(0x1_0000_2000, &mut high).unwrap();
        assert_eq!(&low, b"low-region-data");
        assert_eq!(&high, b"high-region-data");

        // Zstd roundtrip & corrupt header rejection
        #[cfg(target_os = "macos")]
        {
            save_sparse_ram(&mem, &dir, true).unwrap();
            let mem3 = GuestMemory::new(four_gb).unwrap();
            restore_sparse_ram(&mem3, &dir, true).unwrap();
            mem3.read_bytes(0x2000, &mut low).unwrap();
            mem3.read_bytes(0x1_0000_2000, &mut high).unwrap();
            assert_eq!(&low, b"low-region-data");
            assert_eq!(&high, b"high-region-data");

            // Corrupt zstd header / OOB PFN rejected
            let mut bad_raw = vec![0u8; 4096];
            bad_raw[0..8].copy_from_slice(RAM_MAGIC);
            bad_raw[8..12].copy_from_slice(&RAM_VERSION.to_le_bytes());
            bad_raw[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
            bad_raw[16..24].copy_from_slice(&(four_gb as u64).to_le_bytes());
            bad_raw[24..32].copy_from_slice(&1u64.to_le_bytes()); // 1 PFN
            let bad_pfn = ((four_gb / PAGE_SIZE) as u64 + 10).to_le_bytes();
            bad_raw[RAM_HEADER_LEN..RAM_HEADER_LEN + 8].copy_from_slice(&bad_pfn);
            bad_raw[32..36].copy_from_slice(&crc32(&bad_pfn).to_le_bytes());
            bad_raw[36..40].copy_from_slice(&4096u32.to_le_bytes());
            assert!(parse_and_validate_ram_header(&bad_raw, four_gb).is_err());
        }
        #[cfg(not(target_os = "macos"))]
        assert!(save_sparse_ram(&mem, &dir, true).is_err());

        // Mismatched ram.bin size rejected
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("ram.bin"))
            .unwrap();
        f.set_len(1024 * 1024).unwrap();
        assert!(restore_sparse_ram(&mem2, &dir, false).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
