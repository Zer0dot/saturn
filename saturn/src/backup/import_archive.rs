//! Strict framing for import-as-new. The in-place restore format reader is separate.

use super::{BackupError, Members, RUNTIME_DB_MEMBER, USER_DB_MEMBER, VIZ_DB_MEMBER};
use flate2::bufread::GzDecoder;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use tar::Header;

const BLOCK: usize = 512;

/// Extract a single gzip-wrapped tar into caller-owned disposable storage.
/// On error it can contain partial files; discard the directory without using
/// any of them. The caller separately bounds the compressed request.
pub(super) fn unpack<R: Read>(
    reader: R,
    private_dest: &Path,
    max_total_bytes: u64,
) -> Result<Members, BackupError> {
    let mut data = Inflated {
        reader: GzDecoder::new(BufReader::new(reader)),
        remaining: max_total_bytes,
        cap: max_total_bytes,
    };
    let mut members = Members::default();
    let mut block = [0; BLOCK];
    let mut scratch = [0; 16 * 1024];
    loop {
        data.required(&mut block)?;
        if all_zero(&block) {
            break;
        }
        let header = Header::from_byte_slice(&block);
        let (name, size) = member(header)?;
        let slot = match name {
            RUNTIME_DB_MEMBER => &mut members.runtime,
            USER_DB_MEMBER => &mut members.user,
            VIZ_DB_MEMBER => &mut members.viz,
            _ => unreachable!("member names come from the allowlist"),
        };
        if slot.is_some() {
            return Err(archive("duplicate tar member"));
        }
        let path = private_dest.join(name);
        let mut file = File::create_new(&path)?;
        let mut left = size;
        while left != 0 {
            let len = left.min(scratch.len() as u64) as usize;
            data.required(&mut scratch[..len])?;
            file.write_all(&scratch[..len])?;
            left -= len as u64;
        }
        let padding = (BLOCK - (size % BLOCK as u64) as usize) % BLOCK;
        data.required(&mut block[..padding])?;
        if !all_zero(&block[..padding]) {
            return Err(archive("nonzero tar member padding"));
        }
        *slot = Some(path);
    }

    // Tar ends with two zero blocks and can have further zero record padding.
    // Read through EOF (including at the exact budget) to validate gzip's
    // checksum and size, then check the compressed stream also ended there.
    data.required(&mut block)?;
    if !all_zero(&block) {
        return Err(archive("missing second tar end block"));
    }
    while data.block(&mut block)? {
        if !all_zero(&block) {
            return Err(archive("data after tar end blocks"));
        }
    }
    let mut compressed = data.reader.into_inner();
    if !compressed.fill_buf().map_err(read_error)?.is_empty() {
        return Err(archive("data after gzip member"));
    }
    if members.runtime.is_none() {
        return Err(BackupError::MissingRuntimeDb);
    }
    Ok(members)
}

fn member(header: &Header) -> Result<(&'static str, u64), BackupError> {
    let bytes = header.as_bytes();
    let checksum = bytes[..148]
        .iter()
        .chain(&bytes[156..])
        .map(|&byte| u64::from(byte))
        .sum::<u64>()
        + 8 * u64::from(b' ');
    let old = header.as_old();
    if octal(&old.cksum) != Some(checksum) {
        return Err(archive("invalid tar header checksum"));
    }
    if !header.entry_type().is_file() || !all_zero(&old.linkname) {
        return Err(archive("tar members must be plain regular files"));
    }
    let plain = if let Some(ustar) = header.as_ustar() {
        all_zero(&ustar.prefix) && all_zero(&ustar.pad)
    } else if let Some(gnu) = header.as_gnu() {
        all_zero(&gnu.offset)
            && all_zero(&gnu.longnames)
            && all_zero(&gnu.unused)
            && gnu
                .sparse
                .iter()
                .all(|item| all_zero(&item.offset) && all_zero(&item.numbytes))
            && all_zero(&gnu.isextended)
            && all_zero(&gnu.realsize)
            && all_zero(&gnu.pad)
    } else {
        all_zero(&old.pad)
    };
    if !plain {
        return Err(archive("unsupported tar header fields"));
    }
    let name = [RUNTIME_DB_MEMBER, USER_DB_MEMBER, VIZ_DB_MEMBER]
        .into_iter()
        .find(|name| old.name.starts_with(name.as_bytes()) && all_zero(&old.name[name.len()..]))
        .ok_or_else(|| archive("unexpected tar member name"))?;
    let size = octal(&old.size).ok_or_else(|| archive("invalid tar member size"))?;
    Ok((name, size))
}

// The accepted octal fields are at most 12 bytes long, so cannot overflow u64.
fn octal(field: &[u8]) -> Option<u64> {
    let first = field.iter().position(|&byte| byte != b' ')?;
    let value = &field[first..];
    let digits = value.iter().take_while(|byte| matches!(byte, b'0'..=b'7'));
    let (size, len) = digits.fold((0, 0), |(value, len), byte| {
        (value * 8 + u64::from(byte - b'0'), len + 1)
    });
    (len != 0 && value[len..].iter().all(|&byte| matches!(byte, 0 | b' '))).then_some(size)
}

fn all_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == 0)
}

fn archive(message: &str) -> BackupError {
    BackupError::Archive(message.into())
}

fn read_error(error: io::Error) -> BackupError {
    BackupError::Archive(error.to_string())
}

struct Inflated<R> {
    reader: R,
    remaining: u64,
    cap: u64,
}

impl<R: Read> Inflated<R> {
    fn read(&mut self, dest: &mut [u8]) -> Result<usize, BackupError> {
        // Read one additional byte at most so an exact-budget stream can
        // still finish and a too-large one never reaches the output file.
        let limit = (dest.len() as u64).min(self.remaining.saturating_add(1)) as usize;
        let size = loop {
            match self.reader.read(&mut dest[..limit]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => break result.map_err(read_error)?,
            }
        };
        self.remaining = self
            .remaining
            .checked_sub(size as u64)
            .ok_or(BackupError::TooLarge { cap: self.cap })?;
        Ok(size)
    }

    fn block(&mut self, dest: &mut [u8]) -> Result<bool, BackupError> {
        let mut filled = 0;
        while filled < dest.len() {
            match self.read(&mut dest[filled..])? {
                0 if filled == 0 => return Ok(false),
                0 => return Err(archive("truncated tar record")),
                size => filled += size,
            }
        }
        Ok(true)
    }

    fn required(&mut self, dest: &mut [u8]) -> Result<(), BackupError> {
        self.block(dest)?
            .then_some(())
            .ok_or_else(|| archive("truncated tar archive"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use proptest::prelude::*;
    use tar::Builder;

    fn gzip(raw: &[u8]) -> Vec<u8> {
        let mut writer = GzEncoder::new(Vec::new(), Compression::fast());
        writer.write_all(raw).unwrap();
        writer.finish().unwrap()
    }

    fn entry(name: &[u8], payload: &[u8]) -> (Header, Vec<u8>) {
        let mut header = Header::new_gnu();
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_mode(0o600);
        header.set_size(payload.len() as u64);
        header.set_cksum();
        (header, payload.into())
    }

    fn tar(entries: &[(Header, Vec<u8>)]) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        for (header, payload) in entries {
            builder.append(header, payload.as_slice()).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn reject(gz: &[u8]) {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            unpack(gz, dir.path(), 1024 * 1024),
            Err(BackupError::Archive(_))
        ));
    }

    struct Chunked<R>(R);

    impl<R: Read> Read for Chunked<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let end = buf.len().min(7);
            self.0.read(&mut buf[..end])
        }
    }

    #[test]
    fn accepts_current_export_framing_with_or_without_optional_members() {
        let source = tempfile::tempdir().unwrap();
        let payloads = [
            (RUNTIME_DB_MEMBER, vec![0x42; 40_001]),
            (USER_DB_MEMBER, vec![0x23; 512]),
            (VIZ_DB_MEMBER, vec![0x65; 513]),
        ];
        let files: Vec<_> = payloads
            .iter()
            .map(|(name, payload)| {
                let file = source.path().join(name);
                std::fs::write(&file, payload).unwrap();
                file
            })
            .collect();
        let entries: Vec<_> = files
            .iter()
            .zip(payloads.iter())
            .map(|(file, (name, _))| (file.as_path(), *name))
            .collect();
        for count in [1, 3] {
            let wire = super::super::pack_tar_gz(&entries[..count]).unwrap();
            // The input need not be seekable or all available in one read.
            let input = Chunked(wire.as_slice());
            let dest = tempfile::tempdir().unwrap();
            let members = unpack(input, dest.path(), 64 * 1024).unwrap();
            for (path, (name, payload)) in [members.runtime, members.user, members.viz]
                .into_iter()
                .zip(&payloads)
                .take(count)
            {
                let path = path.unwrap();
                assert_eq!(path, dest.path().join(name));
                assert_eq!(std::fs::read(&path).unwrap(), *payload);
            }
            assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), count);
        }
    }

    #[tokio::test]
    async fn extracts_actual_split_store_exports() {
        let source = tempfile::tempdir().unwrap();
        let database = crate::config::DatabaseConfig {
            path: source.path().join(RUNTIME_DB_MEMBER).display().to_string(),
            ..Default::default()
        };
        let store = source.path().join(USER_DB_MEMBER);
        let pool = crate::db::user_store::open(&database, store.to_str(), "default")
            .await
            .unwrap();
        let wire = super::super::export_bundle(&pool, &database.path, None, "default")
            .await
            .unwrap();
        pool.close().await;

        let dest = tempfile::tempdir().unwrap();
        let members = unpack(&*wire, dest.path(), 4 * 1024 * 1024).unwrap();
        for path in [members.runtime, members.user] {
            let ref_header = std::fs::read(path.unwrap()).unwrap();
            assert!(ref_header.starts_with(b"SQLite format 3\0"));
        }
        assert!(members.viz.is_none());
    }

    #[test]
    fn accepts_plain_ustar_and_v7_members() {
        let (mut posix, mut v7) = (Header::new_ustar(), Header::new_old());
        for (header, name) in [(&mut posix, "saturn.db"), (&mut v7, "viz.db")] {
            header.set_path(name).unwrap();
            header.set_size(0);
            header.set_cksum();
        }
        let gz = gzip(&tar(&[(posix, vec![]), (v7, vec![])]));
        let dest = tempfile::tempdir().unwrap();
        let members = unpack(&*gz, dest.path(), 2048).unwrap();
        assert!(members.runtime.unwrap().is_file());
        assert!(members.viz.unwrap().is_file());
        assert!(members.user.is_none());
    }

    #[test]
    fn rejects_missing_duplicate_unknown_or_path_members() {
        let required = entry(b"saturn.db", b"data");
        let gz = gzip(&tar(&[entry(b"viz.db", &[])]));
        let dest = tempfile::tempdir().unwrap();
        assert!(matches!(
            unpack(&*gz, dest.path(), 4096),
            Err(BackupError::MissingRuntimeDb)
        ));
        for name in [
            &b"saturn.db"[..],
            b"info.txt",
            b"./viz.db",
            b"dir/viz.db",
            b"../viz.db",
            b"/viz.db",
            b"dir\\viz.db",
            b"viz.db\0extra",
        ] {
            reject(&gzip(&tar(&[required.clone(), entry(name, &[])])));
        }
        for name in [b"viz.db".as_slice(), b"user.db"] {
            let repeated = entry(name, &[]);
            reject(&gzip(&tar(&[required.clone(), repeated.clone(), repeated])));
        }
    }

    #[test]
    fn rejects_links_special_files_and_tar_extensions_even_with_known_names() {
        for kind in *b"1234567xgLKS" {
            let (mut header, data) = entry(b"saturn.db", b"data");
            header.as_old_mut().linkflag = [kind];
            header.set_cksum();
            reject(&gzip(&tar(&[(header, data)])));
        }
        let (mut header, data) = entry(b"saturn.db", b"data");
        header.as_gnu_mut().unwrap().isextended = [1];
        header.set_cksum();
        reject(&gzip(&tar(&[(header, data)])));
        let mut header = Header::new_ustar();
        header.set_path(RUNTIME_DB_MEMBER).unwrap();
        header.set_size(1);
        header.as_ustar_mut().unwrap().prefix[0] = b'x';
        header.set_cksum();
        reject(&gzip(&tar(&[(header, vec![0])])));
    }

    #[test]
    fn rejects_damage_to_headers_padding_and_tar_terminator() {
        let raw = tar(&[entry(b"saturn.db", b"data")]);
        for truncate in [
            BLOCK - 1,
            BLOCK + 3,
            2 * BLOCK - 1,
            3 * BLOCK,
            4 * BLOCK - 1,
        ] {
            reject(&gzip(&raw[..truncate]));
        }
        for offset in [10, BLOCK + 4, 3 * BLOCK + 1] {
            let mut corrupted = raw.clone();
            corrupted[offset] = 0xff;
            reject(&gzip(&corrupted));
        }
        let (mut header, data) = entry(b"saturn.db", b"data");
        header.as_old_mut().size[0] = b'9';
        header.set_cksum();
        reject(&gzip(&tar(&[(header, data)])));
        let mut trailing = raw.clone();
        trailing.extend([0; BLOCK]);
        trailing[raw.len()] = 1;
        reject(&gzip(&trailing));
        reject(&gzip(&[raw.as_slice(), &[0]].concat()));
    }

    #[test]
    fn validates_gzip_footer_even_at_the_exact_inflated_limit() {
        let raw = tar(&[entry(b"saturn.db", b"data")]);
        let gz = gzip(&raw);
        let n = gz.len();
        let mut bad_crc = gz.clone();
        bad_crc[n - 8] ^= 1;
        let mut bad_length = gz.clone();
        bad_length[n - 4] ^= 1;
        let compressed_trailer = [&*gz, b"trailing"].concat();
        let concatenated = [&*gz, &gzip(&[])].concat();
        for wire in [
            &[][..],
            b"invalid gzip",
            &gz[..n - 9],
            &gz[..n - 1],
            &bad_crc,
            &bad_length,
            &compressed_trailer,
            &concatenated,
        ] {
            let dir = tempfile::tempdir().unwrap();
            assert!(matches!(
                unpack(wire, dir.path(), raw.len() as u64),
                Err(BackupError::Archive(_))
            ));
        }
    }

    #[test]
    fn never_overwrites_existing_destinations() {
        let dest = tempfile::tempdir().unwrap();
        let target = dest.path().join(RUNTIME_DB_MEMBER);
        std::fs::write(&target, b"already here").unwrap();
        let gz = gzip(&tar(&[entry(b"saturn.db", b"untrusted")]));
        assert!(matches!(
            unpack(&*gz, dest.path(), 4096),
            Err(BackupError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read(target).unwrap(), b"already here");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]
        #[test]
        fn inflated_budget_includes_headers_members_and_zero_record_padding(
            payload in proptest::collection::vec(any::<u8>(), 0..=1536),
            extra_zero_blocks in 0..4usize,
        ) {
            let mut raw = tar(&[entry(b"saturn.db", &payload)]);
            raw.resize(raw.len() + extra_zero_blocks * BLOCK, 0);
            let gz = gzip(&raw);
            let full = raw.len() as u64;
            let dest = tempfile::tempdir().unwrap();
            let result = unpack(&*gz, dest.path(), full).unwrap();
            prop_assert_eq!(std::fs::read(result.runtime.unwrap()).unwrap(), payload);
            for cap in [0, (BLOCK + 1) as u64, full - 1] {
                let dest = tempfile::tempdir().unwrap();
                let result = unpack(&*gz, dest.path(), cap);
                let limit_error = matches!(result, Err(BackupError::TooLarge { cap: seen }) if seen == cap);
                prop_assert!(limit_error);
            }
        }
    }
}
