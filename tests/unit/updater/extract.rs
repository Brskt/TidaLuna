//! Tests for `src/updater/extract.rs`, attached to it by `#[path]`.

#[cfg(target_os = "linux")]
mod tar_gz {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use updater_contract::{FileEntry, Manifest};

    use super::super::{ExpectedFiles, extract_archive};

    fn manifest(files: &[(&str, u64)]) -> Manifest {
        Manifest {
            version: "2.0.0".into(),
            min_version: "0.0.0".into(),
            target: String::new(),
            files: files
                .iter()
                .map(|(path, size)| {
                    (
                        (*path).to_owned(),
                        FileEntry {
                            sha256: String::new(),
                            size: *size,
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
            sandbox_protocol_required: None,
            delta_from: None,
        }
    }

    /// A gzipped tarball under the release's wrapper folder; each entry's declared size and mode
    /// as given, its data `body`.
    fn tarball(dir: &Path, entries: &[(&str, u64, u32, &[u8])]) -> std::path::PathBuf {
        let path = dir.join("update.tar.gz");
        let gz = flate2::write::GzEncoder::new(
            fs::File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut builder = tar::Builder::new(gz);
        for (name, declared, mode, body) in entries {
            let mut header = tar::Header::new_gnu();
            header
                .set_path(format!("tidalunar_2.0.0_linux_amd64/{name}"))
                .unwrap();
            header.set_size(*declared);
            header.set_mode(*mode);
            header.set_cksum();
            builder.append(&header, *body).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn extract(entries: &[(&str, u64, u32, &[u8])], listed: &[(&str, u64)]) -> anyhow::Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let archive = tarball(dir.path(), entries);
        let dest = dir.path().join("out");
        fs::create_dir(&dest).unwrap();
        extract_archive(&archive, &dest, ExpectedFiles::of(&manifest(listed)))
    }

    #[test]
    fn a_file_whose_archive_size_differs_from_the_manifest_is_refused() {
        let body = vec![0u8; 4096];
        let err = extract(&[("lib.bin", 4096, 0o644, &body)], &[("lib.bin", 10)]).unwrap_err();
        assert!(err.to_string().contains("in the manifest"), "got: {err}");
    }

    #[test]
    fn a_file_listed_twice_in_the_archive_is_refused() {
        let err = extract(
            &[("lib.bin", 1, 0o644, b"a"), ("lib.bin", 1, 0o644, b"b")],
            &[("lib.bin", 1)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("twice"), "got: {err}");
    }

    /// What the manifest does not list is read past, never written, and bounded: a large one ends
    /// the extraction instead of being decompressed to the end.
    #[test]
    fn an_unlisted_entry_is_not_written_and_a_large_one_ends_the_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tarball(
            dir.path(),
            &[("README", 6, 0o644, b"readme"), ("lib.bin", 1, 0o644, b"a")],
        );
        let dest = dir.path().join("out");
        fs::create_dir(&dest).unwrap();
        extract_archive(
            &archive,
            &dest,
            ExpectedFiles::of(&manifest(&[("lib.bin", 1)])),
        )
        .unwrap();
        assert!(!dest.join("README").exists());
        assert!(dest.join("lib.bin").exists());

        let filler = vec![0u8; 4 * 1024 * 1024];
        let err = extract(
            &[("filler", filler.len() as u64, 0o644, &filler)],
            &[("lib.bin", 1)],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("cap"), "got: {err:#}");
    }

    /// Only two modes reach the install, whatever the archive says.
    #[test]
    fn modes_come_out_as_executable_or_readable() {
        let dir = tempfile::tempdir().unwrap();
        let rows: [(&str, u32, u32); 5] = [
            ("world_writable", 0o777, 0o755),
            ("group_writable", 0o666, 0o644),
            ("unreadable", 0o000, 0o644),
            ("owner_only", 0o700, 0o755),
            ("plain", 0o644, 0o644),
        ];
        let entries: Vec<(&str, u64, u32, &[u8])> = rows
            .iter()
            .map(|(name, mode, _)| (*name, 1, *mode, b"x".as_slice()))
            .collect();
        let listed: Vec<(&str, u64)> = rows.iter().map(|(name, _, _)| (*name, 1)).collect();
        let archive = tarball(dir.path(), &entries);
        let dest = dir.path().join("out");
        fs::create_dir(&dest).unwrap();
        extract_archive(&archive, &dest, ExpectedFiles::of(&manifest(&listed))).unwrap();

        for (name, _, expected) in rows {
            let mode = fs::metadata(dest.join(name)).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, expected, "{name}");
        }
    }
}
