use super::*;

// Reference parser from before the allocation and timestamp changes.
fn legacy_mlsd(line: &str) -> Result<Option<RemoteEntry>, String> {
    let (facts, name) = line.split_once(' ').ok_or("Invalid MLSD line")?;
    let mut kind = None;
    let mut size = 0;
    let mut modified = None;
    let mut mode = None;
    let mut permission = None;
    for fact in facts.split(';') {
        if let Some((key, value)) = fact.split_once('=') {
            if key.eq_ignore_ascii_case("type") {
                kind = Some(value.to_ascii_lowercase());
            }
            if key.eq_ignore_ascii_case("size") {
                size = value.parse::<u64>().map_err(err)?;
            }
            if key.eq_ignore_ascii_case("modify") {
                modified = legacy_mlsd_time(value);
            }
            if key.eq_ignore_ascii_case("unix.mode") {
                mode = u32::from_str_radix(value, 8).ok().map(|m| m & 0o7777);
            }
            if key.eq_ignore_ascii_case("perm") {
                permission = Some(value.to_owned());
            }
        }
    }
    match kind.as_deref() {
        Some("cdir" | "pdir") => Ok(None),
        Some(kind) => {
            validate_name(name)?;
            Ok(Some(RemoteEntry {
                name: name.to_owned(),
                is_dir: kind == "dir",
                size,
                is_symlink: kind == "link" || kind.contains("slink"),
                modified,
                mode,
                permission,
            }))
        }
        None => Err("MLSD entry has no type".into()),
    }
}
fn legacy_mlsd_time(value: &str) -> Option<i64> {
    let digits = value.split('.').next()?;
    if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |range: std::ops::Range<usize>| digits[range].parse::<i64>().ok();
    unix_seconds(
        n(0..4)?,
        n(4..6)?,
        n(6..8)?,
        n(8..10)?,
        n(10..12)?,
        n(12..14)?,
    )
}

#[test]
fn mlsd_borrowed_facts_match_legacy_including_malformed_and_duplicate_values() {
    let dates = [
        "20240229123456",
        "20240229123456.789",
        "20240229123456.",
        "20240229123456.\u{2603}",
        "00000101000000",
        "20241301121212",
        "20240101240000",
        "20240101000060",
        "20240101000061",
        "2024022912345",
        "20240229123456x",
        "20240229123456\u{e9}",
        "202402291234.56",
        "\u{ff12}0240229123456",
        "",
    ];
    for date in dates {
        assert_eq!(parse_mlsd_time(date), legacy_mlsd_time(date), "{date:?}");
    }
    for kind in [
        "file",
        "DIR",
        "cDiR",
        "PDIR",
        "LiNk",
        "OS.unix=sLiNk:/a",
        "\u{e9}SLINK",
        "",
        "custom",
        "slink",
    ] {
        for name in [
            "normal.txt",
            " name.txt ",
            "\u{d55c}\u{ae00}.txt",
            ".",
            "..",
            "",
            "bad/name",
            "line\nfeed",
        ] {
            for date in dates {
                let line =
                    format!("TYPE={kind};size=42;Modify={date};UNIX.mode=0754;perm=radfw; {name}");
                assert_eq!(parse_mlsd(&line), legacy_mlsd(&line), "{line:?}");
            }
        }
    }
    for line in [
        "no separator",
        "size=12; orphan",
        "type=file;type=dir;perm=old;perm=new; item",
        "type=dir;size=no;type=cdir; .",
        "type=dir;size=18446744073709551616; item",
        "type=dir;UNIX.mode=invalid; item",
        "type=dir;modify=20240101000000;modify=invalid; item",
        "type=cdir;size=0;perm=a; .",
    ] {
        assert_eq!(parse_mlsd(line), legacy_mlsd(line), "{line:?}");
    }
}

#[test]
#[ignore = "explicit 100k MLSD listing parsing A/B"]
fn mlsd_listing_parser_ab_benchmark() {
    let lines: Vec<_> = (0..100_000).map(|i| {
            let kind = match i % 13 {0=>"dir",1=>"OS.unix=SLINK:/folder",2=>"cdir",_=>"file"};
            format!("type={kind};size={};modify=20261211123456.120;UNIX.mode=0755;perm=radfw; folder-{:06}-\u{d55c}\u{ae00}", i * 271, i)
        }).collect();
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..7 {
        let mut result = [Vec::new(), Vec::new()];
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let parse = if mode == 0 { legacy_mlsd } else { parse_mlsd };
            let start = Instant::now();
            result[mode] = lines
                .iter()
                .map(|line| parse(line).unwrap())
                .collect::<Vec<_>>();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            times[mode].push(ms);
            println!(
                "MLSD_PARSE_AB round={round} mode={mode} rows={} ms={ms:.3}",
                lines.len()
            );
        }
        assert_eq!(result[0], result[1]);
    }
    for t in &mut times {
        t.sort_by(f64::total_cmp);
    }
    println!(
        "MLSD_PARSE_MEDIAN rows={} old_ms={:.3} new_ms={:.3}",
        lines.len(),
        times[0][3],
        times[1][3]
    );
}

#[test]
fn posix_ascii_metadata_matches_regex_and_preserves_link_validation() {
    let now = unix_seconds(2026, 12, 11, 0, 0, 0).unwrap();
    for mode in [
        "-rw-r--r--",
        "drwxr-x---",
        "lrwxrwxrwx",
        "-rwsr-xr-T",
        "-wwwwwwwww",
        "xrw-r--r--",
        "-rwxrwxrw?",
        "drwxr-x---+",
        "-rw-r--r--@",
        "-rw-r--r--.",
    ] {
        for sep in [" ", "  ", "\t", "\u{a0}", "\r\n", ""] {
            for clock in ["13:07", "2024", "9:09", "99:99", "\u{ff12}024", "20244"] {
                for name in [
                    "file.txt",
                    " leading  trailing ",
                    "\u{d55c}\u{ae00}",
                    "bad/name",
                    ".",
                    "",
                    "link -> target",
                    "x -> y -> z",
                    "line\nfeed",
                    "tab\tname",
                ] {
                    let line = format!(
                        "{mode}{sep}1{sep}user{sep}group{sep}42{sep}Dec{sep}11{sep}{clock} {name}"
                    );
                    assert_eq!(
                        parse_posix_at(&line, now),
                        parse_posix_regex(&line, now),
                        "{line:?}"
                    );
                }
            }
        }
    }
    let base = b"-rw-r--r-- 12 user group 123456 Dec 11 13:07 file.txt";
    // Mutating every ASCII metadata position also covers malformed
    // boundaries, special characters and numeric overflows.
    for i in 0..base.len() {
        for b in [b' ', b'\t', b'\r', b'\n', b'9', b'a', b':', b'/', 0, 127] {
            let mut mutated = base.to_vec();
            mutated[i] = b;
            let line = std::str::from_utf8(&mutated).unwrap();
            assert_eq!(
                parse_posix_at(line, now),
                parse_posix_regex(line, now),
                "{line:?}"
            );
        }
    }
    let line = "-rw-r--r-- 1 user group 18446744073709551616 Dec 11 2024 overflow";
    assert_eq!(parse_posix_at(line, now), parse_posix_regex(line, now));
    assert!(ascii_posix_fields("-rw-r--r-- 1 u g 12 Dec 11 13:07 \u{d55c}\u{ae00}.txt").is_some());
}

#[test]
#[ignore = "explicit 100k POSIX LIST parsing A/B"]
fn posix_listing_parser_ab_benchmark() {
    let now = unix_seconds(2026, 12, 11, 0, 0, 0).unwrap();
    let lines: Vec<_> = (0..100_000)
        .map(|i| {
            let (mode, name) = match i % 13 {
                0 => ("drwxr-xr-x+", format!("folder-{i:06}")),
                1 => ("lrwxrwxrwx", format!("link-{i:06} -> /folder")),
                _ => ("-rw-r--r--", format!("file-{i:06}-\u{d55c}\u{ae00}.txt")),
            };
            format!("{mode} 1 user group {} Dec 11 13:07 {name}", i * 271)
        })
        .collect();
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..7 {
        let mut results = [Vec::new(), Vec::new()];
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let parse = if mode == 0 {
                parse_posix_regex
            } else {
                parse_posix_at
            };
            let t = Instant::now();
            results[mode] = lines
                .iter()
                .map(|line| parse(line, now).unwrap())
                .collect::<Vec<_>>();
            let ms = t.elapsed().as_secs_f64() * 1000.;
            times[mode].push(ms);
            println!(
                "POSIX_PARSE_AB round={round} mode={mode} rows={} ms={ms:.3}",
                lines.len()
            );
        }
        assert_eq!(results[0], results[1]);
    }
    for t in &mut times {
        t.sort_by(f64::total_cmp);
    }
    println!(
        "POSIX_PARSE_MEDIAN rows={} old_ms={:.3} new_ms={:.3}",
        lines.len(),
        times[0][3],
        times[1][3]
    );
}

#[test]
fn listings_carry_times_and_permission_modes() {
    let entry = parse_mlsd("type=file;size=12;modify=20240229123456.789;UNIX.mode=0754; data.bin")
        .unwrap()
        .unwrap();
    assert_eq!(
        (entry.name.as_str(), entry.size, entry.modified, entry.mode),
        ("data.bin", 12, Some(1_709_210_096), Some(0o754))
    );
    assert_eq!(
        parse_mlsd("type=dir; folder").unwrap().unwrap().modified,
        None
    );
    // The listing's own permission text (original attribute cell on FTP panes): MLSD "perm" fact, LIST mode column.
    assert_eq!(
        parse_mlsd("type=dir;perm=eldfmcp; pub")
            .unwrap()
            .unwrap()
            .permission
            .as_deref(),
        Some("eldfmcp")
    );
    assert_eq!(
        parse_mlsd("type=file;size=1; plain")
            .unwrap()
            .unwrap()
            .permission,
        None
    );
    // 2024-06-01 00:00:00 UTC
    let now = unix_seconds(2024, 6, 1, 0, 0, 0).unwrap();
    let file = parse_posix_at("-rwsr-xr-T 1 user group 42 Mar 05 13:07 report.txt", now).unwrap();
    assert_eq!(
        (file.mode, file.modified),
        (Some(0o5754), unix_seconds(2024, 3, 5, 13, 7, 0))
    );
    assert_eq!(file.permission.as_deref(), Some("-rwsr-xr-T"));
    let older = parse_posix_at("drwxr-x--- 2 user group 4096 Dec 24 08:00 archive", now).unwrap();
    assert_eq!(
        (older.is_dir, older.mode, older.modified),
        (true, Some(0o750), unix_seconds(2023, 12, 24, 8, 0, 0)),
        "a future clock date is last year"
    );
    let dated = parse_posix_at("-rw-r--r-- 1 u g 0 Jan 02 2001 old.txt", now).unwrap();
    assert_eq!(dated.modified, unix_seconds(2001, 1, 2, 0, 0, 0));
    assert_eq!(posix_mode("rwxrwsrwt"), 0o3777);
    assert_eq!(year_of(now), 2024);
    assert_eq!(
        year_of(unix_seconds(2023, 12, 31, 23, 59, 59).unwrap()),
        2023
    );
    assert_eq!(parse_mlsd_time("2024022912345"), None);
}
