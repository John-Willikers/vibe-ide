use super::*;

const GB: u64 = GIB;

fn vol(letter: &str, fs: &str, kind: &str, free_gb: u64) -> ProbeVolume {
    ProbeVolume {
        letter: Some(letter.into()),
        label: Some(format!("{letter} drive")),
        filesystem: Some(fs.into()),
        drive_type: Some(kind.into()),
        free: free_gb * GB,
        size: 2000 * GB,
    }
}

/// C: (NTFS, 80 GB free), E: (NTFS, 600 GB free), F: (FAT32 stick), the
/// G: DVD drive, a hidden volume, a network drive on H:.
fn probe() -> Probe {
    Probe {
        build: 22631,
        devdrive: true,
        volumes: vec![
            vol("C", "NTFS", "Fixed", 80),
            vol("E", "NTFS", "Fixed", 600),
            vol("F", "FAT32", "Removable", 10),
            vol("G", "", "CD-ROM", 0),
            ProbeVolume {
                letter: Some(String::new()),
                filesystem: Some("NTFS".into()),
                drive_type: Some("Fixed".into()),
                free: 500 * GB,
                ..Default::default()
            },
        ],
        used: vec!["C".into(), "E".into(), "F".into(), "G".into(), "H".into()],
    }
}

fn spec(path: &str, size_gb: u64, letter: char) -> DevDriveSpec {
    DevDriveSpec {
        vhdx_path: path.into(),
        size_gb,
        letter,
        label: "Vibe".into(),
    }
}

fn nothing_exists(_: &str) -> bool {
    false
}

fn failing(checks: &[DevDriveCheck]) -> Vec<&str> {
    checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.id.as_str())
        .collect()
}

#[test]
fn parses_the_probe_output() {
    let out = "\u{feff}{\"build\":22631,\"devdrive\":true,\"volumes\":[{\"letter\":\"E\",\
               \"label\":\"Data\",\"filesystem\":\"NTFS\",\"type\":\"Fixed\",\"free\":1073741824,\
               \"size\":2147483648},{\"letter\":\"\",\"label\":null,\"filesystem\":\"FAT32\",\
               \"type\":\"Fixed\",\"free\":0,\"size\":104857600}],\"used\":[\"C\",\"E\"]}\r\n";
    let p = parse_probe(out).unwrap();
    assert_eq!(p.build, 22631);
    assert!(p.devdrive);
    assert_eq!(p.volumes.len(), 2);
    assert_eq!(p.volumes[0].letter(), Some('E'));
    assert_eq!(p.volumes[1].letter(), None);
    assert_eq!(p.volumes[1].label, None);
    assert_eq!(p.used, ["C", "E"]);
    // Missing fields default.
    assert_eq!(parse_probe("{}").unwrap(), Probe::default());
    assert!(parse_probe("Get-Volume : not recognized").is_err());
}

#[test]
fn usable_volumes_are_fixed_ntfs_or_refs_with_a_letter() {
    let v = usable_volumes(&probe());
    let roots: Vec<&str> = v.iter().map(|v| v.root.as_str()).collect();
    assert_eq!(roots, ["E:\\", "C:\\"], "most free space first");
    assert_eq!(v[0].free_bytes, 600 * GB);
    assert_eq!(v[0].label, "E drive");
}

#[test]
fn free_letters_skip_every_used_one() {
    let free = free_letters(&probe());
    assert_eq!(free.first(), Some(&'D'));
    for taken in ['C', 'E', 'F', 'G', 'H'] {
        assert!(!free.contains(&taken), "{taken}");
    }
    assert_eq!(free.last(), Some(&'Z'));
    let mut p = probe();
    p.used = ('D'..='Z').map(String::from).collect();
    assert!(free_letters(&p).is_empty());
}

#[test]
fn suggestion_uses_the_projects_drive_and_sizes_from_projects_and_space() {
    let p = probe();
    // Projects on E:, 100 GB at most: twice that, under half of 600 GB.
    let s = suggest(&p, "E:\\vibed", 100 * GB, &nothing_exists).unwrap();
    assert_eq!(s.vhdx_path, "E:\\VibeDevDrive.vhdx");
    assert_eq!(s.size_gb, 200);
    assert_eq!(s.letter, 'D');
    assert_eq!(s.label, "Vibe");
    // Huge projects: half the free space.
    assert_eq!(
        suggest(&p, "E:\\vibed", 900 * GB, &nothing_exists)
            .unwrap()
            .size_gb,
        300
    );
    // Tiny projects: never under the minimum.
    assert_eq!(
        suggest(&p, "E:\\vibed", GB, &nothing_exists)
            .unwrap()
            .size_gb,
        50
    );
    // Projects on C: (80 GB free): C:, at the minimum.
    let c = suggest(&p, "C:\\Users\\me\\vibed", 30 * GB, &nothing_exists).unwrap();
    assert_eq!(
        (c.vhdx_path.as_str(), c.size_gb),
        ("C:\\VibeDevDrive.vhdx", 50)
    );
    // A taken name gets a number.
    let taken = |p: &str| p == "E:\\VibeDevDrive.vhdx";
    assert_eq!(
        suggest(&p, "E:\\vibed", 0, &taken).unwrap().vhdx_path,
        "E:\\VibeDevDrive-2.vhdx"
    );
}

#[test]
fn suggestion_moves_off_a_drive_too_small() {
    let mut p = probe();
    p.volumes[0].free = 20 * GB; // C:
    let s = suggest(&p, "C:\\Users\\me\\vibed", 0, &nothing_exists).unwrap();
    assert!(s.vhdx_path.starts_with("E:\\"));
    p.volumes[1].free = 49 * GB; // E:
    assert_eq!(suggest(&p, "C:\\vibed", 0, &nothing_exists), None);
}

#[test]
fn a_good_spec_passes_every_check() {
    let c = checks(
        &probe(),
        &spec("E:\\Dev Drives\\Vibe Drive.vhdx", 200, 'x'),
        &nothing_exists,
    );
    assert_eq!(failing(&c), Vec::<&str>::new(), "{c:#?}");
    let ids: Vec<&str> = c.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "windows", "devdrive", "path", "size", "space", "letter", "label"
        ]
    );
}

#[test]
fn old_windows_and_missing_devdrive_fail_with_reasons() {
    let mut p = probe();
    p.build = 19045;
    p.devdrive = false;
    let c = checks(&p, &spec("E:\\a.vhdx", 50, 'X'), &nothing_exists);
    assert_eq!(failing(&c), ["windows", "devdrive"]);
    assert!(c[0].detail.contains("19045") && c[0].detail.contains("22621"));
    assert!(c[1].detail.contains("-DevDrive"));
}

#[test]
fn bad_choices_fail_their_checks() {
    let p = probe();
    // Not enough space on C: for 100 GB, letter taken.
    let c = checks(&p, &spec("C:\\a.vhdx", 100, 'E'), &nothing_exists);
    assert_eq!(failing(&c), ["space", "letter"]);
    // Below the minimum.
    assert_eq!(
        failing(&checks(&p, &spec("E:\\a.vhdx", 49, 'X'), &nothing_exists)),
        ["size"]
    );
    // A FAT32 stick, a DVD drive, a drive that isn't there.
    for path in ["F:\\a.vhdx", "G:\\a.vhdx", "Q:\\a.vhdx"] {
        assert_eq!(
            failing(&checks(&p, &spec(path, 50, 'X'), &nothing_exists)),
            ["path", "space"]
        );
    }
    // The file is there already.
    let exists = |_: &str| true;
    assert_eq!(
        failing(&checks(&p, &spec("E:\\a.vhdx", 50, 'X'), &exists)),
        ["path"]
    );
    // An empty label.
    let mut s = spec("E:\\a.vhdx", 50, 'X');
    s.label = "  ".into();
    assert_eq!(failing(&checks(&p, &s, &nothing_exists)), ["label"]);
}

#[test]
fn path_validation() {
    for ok in [
        "E:\\VibeDevDrive.vhdx",
        "e:\\Dev Drives\\My Drive.VHDX",
        "C:\\Users\\Bob O'Neil\\drive.vhdx",
        "D:\\ünïcode\\d.vhdx",
    ] {
        assert_eq!(validate_path(ok), Ok(()), "{ok}");
    }
    for bad in [
        "",
        "VibeDevDrive.vhdx",
        "\\\\server\\share\\d.vhdx",
        "E:VibeDevDrive.vhdx",
        "E:/VibeDevDrive.vhdx",
        "E:\\VibeDevDrive.vhd",
        "E:\\.vhdx",
        "E:\\a\\..\\b.vhdx",
        "E:\\a\\\\b.vhdx",
        "E:\\say \"hi\".vhdx",
        "E:\\a|b.vhdx",
        "E:\\a:b.vhdx",
        "E:\\trailing \\b.vhdx",
        "E:\\line\nbreak.vhdx",
    ] {
        assert!(validate_path(bad).is_err(), "{bad:?}");
    }
    assert!(validate_path(&format!("E:\\{}.vhdx", "a".repeat(250))).is_err());
}

#[test]
fn size_letter_and_label_validation() {
    assert!(validate_size(49).is_err());
    assert_eq!(validate_size(50), Ok(()));
    assert_eq!(validate_size(DEV_DRIVE_MAX_GB), Ok(()));
    assert!(validate_size(DEV_DRIVE_MAX_GB + 1).is_err());

    assert_eq!(validate_letter('x'), Ok('X'));
    assert_eq!(validate_letter('D'), Ok('D'));
    for bad in ['A', 'b', 'C', '1', ':', 'é'] {
        assert!(validate_letter(bad).is_err(), "{bad}");
    }

    assert_eq!(validate_label("Vibe"), Ok(()));
    assert_eq!(validate_label("Bob's drive"), Ok(()));
    assert_eq!(validate_label(&"a".repeat(32)), Ok(()));
    assert!(validate_label(&"a".repeat(33)).is_err());
    for bad in ["", "a\\b", "a:b", "a\"b", "tab\there"] {
        assert!(validate_label(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn preflight_suggests_and_checks() {
    let p = preflight_from(&probe(), None, "E:\\vibed", 10 * GB, &nothing_exists);
    assert!(p.windows && p.ready, "{p:#?}");
    let s = p.spec.clone().unwrap();
    assert_eq!(
        (s.vhdx_path.as_str(), s.size_gb, s.letter),
        ("E:\\VibeDevDrive.vhdx", 50, 'D')
    );
    assert_eq!(p.volumes.len(), 2);
    assert_eq!(p.largest_project_bytes, 10 * GB);

    // The user's spec is checked as given (letter upper-cased).
    let p = preflight_from(
        &probe(),
        Some(spec(" E:\\x.vhdx ", 50, 'e')),
        "E:\\vibed",
        0,
        &nothing_exists,
    );
    assert!(!p.ready);
    assert_eq!(failing(&p.checks), ["letter"]);
    assert_eq!(p.spec.unwrap().vhdx_path, "E:\\x.vhdx");

    // No drive with room: nothing suggested, the reason in the path check.
    let mut small = probe();
    for v in &mut small.volumes {
        v.free = GB;
    }
    let p = preflight_from(&small, None, "E:\\vibed", 0, &nothing_exists);
    assert!(!p.ready && p.spec.is_none());
    let path = p.checks.iter().find(|c| c.id == "path").unwrap();
    assert!(!path.ok && path.detail.contains("50 GB"), "{path:?}");
}

#[test]
fn not_windows_says_so() {
    let p = not_windows();
    assert!(!p.windows && !p.ready && p.spec.is_none());
    assert_eq!(p.checks.len(), 1);
    assert!(p.checks[0].detail.contains("Windows 11"));
}

#[test]
fn largest_tree_measures_the_biggest_project() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    std::fs::create_dir_all(a.join("src/deep")).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("one"), vec![0u8; 1000]).unwrap();
    std::fs::write(a.join("src/deep/two"), vec![0u8; 2000]).unwrap();
    std::fs::write(b.join("three"), vec![0u8; 500]).unwrap();
    let paths = [a, b, dir.path().join("missing")].map(|p| p.to_string_lossy().into_owned());
    assert_eq!(largest_tree(&paths, Duration::from_secs(10)), 3000);
    assert_eq!(largest_tree(&[], Duration::from_secs(1)), 0);
}

#[test]
fn base64_and_encoded_commands() {
    assert_eq!(base64(b""), "");
    assert_eq!(base64(b"f"), "Zg==");
    assert_eq!(base64(b"fo"), "Zm8=");
    assert_eq!(base64(b"foo"), "Zm9v");
    assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    // What `[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes('dir'))` gives.
    assert_eq!(encoded_command("dir"), "ZABpAHIA");
}

#[test]
fn base64_and_encoded_commands_decode_back() {
    for s in [&b""[..], b"f", b"fo", b"foo", b"foobar", &[0, 255, 128, 7]] {
        assert_eq!(unbase64(&base64(s)).as_deref(), Some(s));
    }
    assert_eq!(unbase64("Zg"), None);
    assert_eq!(unbase64("Z==="), None);
    assert_eq!(unbase64("Zg==Zg=="), None);
    assert_eq!(unbase64("Z!=="), None);
    let args = format!(
        "-NoProfile -EncodedCommand {} ",
        encoded_command("Get-Date 'é'")
    );
    assert_eq!(decoded_command(&args).as_deref(), Some("Get-Date 'é'"));
    assert_eq!(decoded_command("-NoProfile -File x.ps1"), None);
}
