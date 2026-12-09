use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

fn dupey() -> Command {
    Command::new(env!("CARGO_BIN_EXE_dupey"))
}

fn fixture_dir(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dupey-cli-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (fname, body) in files {
        let path = dir.join(fname);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }
    dir
}

fn scan_json(dir: &Path) -> serde_json::Value {
    scan_json_with(dir, &[])
}

fn scan_json_with(dir: &Path, extra: &[&str]) -> serde_json::Value {
    let out = dupey()
        .arg("scan")
        .arg(dir)
        .arg("--json")
        .args(extra)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn set_mtime(path: &Path, unix_secs: u64) {
    let t = UNIX_EPOCH + Duration::from_secs(unix_secs);
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn scanned_paths(v: &serde_json::Value) -> Vec<String> {
    v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().replace('\\', "/"))
        .collect()
}

fn unsupported_cjk_pdf() -> Vec<u8> {
    let content = "BT /F1 12 Tf 72 720 Td <0041> Tj ET\n";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
         /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>"
            .to_string(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /TestKorean \
         /Encoding /UniKS-UCS2-H /DescendantFonts [5 0 R] >>"
            .to_string(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /TestKorean \
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Korea1) /Supplement 1 >> \
         /DW 1000 >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", i + 1, body));
    }
    let xref_at = pdf.len();
    let n = objects.len() + 1;
    pdf.push_str(&format!("xref\n0 {n}\n0000000000 65535 f \n"));
    for off in offsets {
        pdf.push_str(&format!("{off:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size {n} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n"
    ));
    pdf.into_bytes()
}

fn empty_page_pdf() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", i + 1, body));
    }
    let xref_at = pdf.len();
    let n = objects.len() + 1;
    pdf.push_str(&format!("xref\n0 {n}\n0000000000 65535 f \n"));
    for off in offsets {
        pdf.push_str(&format!("{off:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size {n} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n"
    ));
    pdf.into_bytes()
}

fn report_hwp(date: &str, value: &str) -> Vec<u8> {
    use std::io::Write;
    let mut section = Vec::new();
    let mut record = |tag: u32, level: u32, data: &[u8]| {
        section
            .extend_from_slice(&(tag | (level << 10) | ((data.len() as u32) << 20)).to_le_bytes());
        section.extend_from_slice(data);
    };
    record(66, 0, &[0; 22]);
    for text in [PROPOSAL, "일일 보고서"] {
        record(
            67,
            1,
            &text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
    }
    record(75, 2, &[0; 22]);
    for text in [date, value] {
        record(72, 2, &[0; 34]);
        record(66, 2, &[0; 22]);
        record(
            67,
            3,
            &text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
    }
    let mut ole = cfb::CompoundFile::create(std::io::Cursor::new(Vec::new())).unwrap();
    let mut header = [0; 256];
    header[..17].copy_from_slice(b"HWP Document File");
    header[32..36].copy_from_slice(&0x05000300u32.to_le_bytes());
    ole.create_stream("FileHeader")
        .unwrap()
        .write_all(&header)
        .unwrap();
    ole.create_storage("BodyText").unwrap();
    ole.create_stream("BodyText/Section0")
        .unwrap()
        .write_all(&section)
        .unwrap();
    ole.into_inner().into_inner()
}

#[test]
fn hwp_date_and_cell_edits_are_near_but_never_exact() {
    let dir = fixture_dir("hwp-report-edits", &[]);
    for (name, date, value) in [
        ("a.hwp", "2026-09-14", "1,200"),
        ("b.hwp", "2026-09-15", "1,200"),
        ("c.hwp", "2026-09-14", "1,201"),
        ("copy.hwp", "2026-09-14", "1,200"),
    ] {
        std::fs::write(dir.join(name), report_hwp(date, value)).unwrap();
    }
    for other in ["b.hwp", "c.hwp"] {
        let out = dupey()
            .arg("compare")
            .arg(dir.join("a.hwp"))
            .arg(dir.join(other))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("exact_equal\tfalse"),
            "{:?}",
            out
        );
    }
    let v = scan_json(&dir);
    assert!(v["errors"].as_array().unwrap().is_empty());
    assert_eq!(v["families"].as_array().unwrap().len(), 1, "{v}");
    let files = v["files"].as_array().unwrap();
    assert_ne!(files[0]["content_hash"], files[1]["content_hash"]);
    assert_ne!(files[0]["content_hash"], files[2]["content_hash"]);
    assert_eq!(files[0]["content_hash"], files[3]["content_hash"]);
    let edges = v["families"][0]["edges"].as_array().unwrap();
    assert!(edges.iter().any(|e| e["relation"] == "near"), "{v}");
    for edge in edges.iter().filter(|e| e["relation"] == "exact") {
        let a = Path::new(edge["a"].as_str().unwrap()).file_name().unwrap();
        let b = Path::new(edge["b"].as_str().unwrap()).file_name().unwrap();
        assert!(a == "a.hwp" && b == "copy.hwp", "false exact edge: {edge}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn legacy_hwp_is_compared_and_scanned_through_the_public_commands() {
    let dir = fixture_dir("hwp3-업무자료", &[]);
    for (name, value) in [("a.hwp", "100"), ("b.hwp", "101"), ("copy.hwp", "100")] {
        let text = format!("Daily report 2026-09-15 amount {value}");
        let mut bytes = b"HWP Document File V3.00 \x1a\x01\x02\x03\x04\x05".to_vec();
        bytes.resize(30 + 128 + 1008 + 16, 0);
        let mut paragraph = vec![0; 43 + 187 + 14];
        paragraph[1..3].copy_from_slice(&((text.len() + 1) as u16).to_le_bytes());
        paragraph[3..5].copy_from_slice(&1u16.to_le_bytes());
        bytes.extend(paragraph);
        bytes.extend(text.encode_utf16().chain([13]).flat_map(u16::to_le_bytes));
        bytes.extend([0; 43]);
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    for (other, equal) in [("b.hwp", false), ("copy.hwp", true)] {
        let out = dupey()
            .arg("compare")
            .arg(dir.join("a.hwp"))
            .arg(dir.join(other))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&format!("exact_equal\t{equal}")),
            "{out:?}"
        );
    }
    let scan = scan_json(&dir);
    assert!(scan["errors"].as_array().unwrap().is_empty(), "{scan}");
    let files = scan["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    assert_ne!(files[0]["content_hash"], files[1]["content_hash"]);
    assert_eq!(files[0]["content_hash"], files[2]["content_hash"]);
    for file in files {
        let out = dupey()
            .arg("fingerprint")
            .arg(file["path"].as_str().unwrap())
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains(&format!(
            "exact\t{}",
            file["content_hash"].as_str().unwrap()
        )));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn compare_empty_extractions_uses_original_bytes() {
    let dir = fixture_dir("compare-empty", &[]);
    let a = empty_page_pdf();
    let mut b = a.clone();
    b.extend_from_slice(b"\n% Different original file\n");
    std::fs::write(dir.join("a.pdf"), &a).unwrap();
    std::fs::write(dir.join("b.pdf"), &b).unwrap();
    std::fs::write(dir.join("copy.pdf"), &a).unwrap();
    for (other, expected) in [("b.pdf", false), ("copy.pdf", true)] {
        let out = dupey()
            .arg("compare")
            .arg(dir.join("a.pdf"))
            .arg(dir.join(other))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("exact_equal\t{expected}")));
    }
    for name in ["a.pdf", "b.pdf"] {
        let out = dupey()
            .arg("fingerprint")
            .arg(dir.join(name))
            .output()
            .unwrap();
        assert!(out.status.success());
        let expected = dupey_core::byte_hash_hex(&std::fs::read(dir.join(name)).unwrap());
        assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("exact\t{expected}")));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn malformed_hwp_is_reported_without_hashing_its_valid_prefix() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = fixture_dir("hwp-malformed", &[]);
    let bytes = report_hwp("2026-09-15", "1,200");
    std::fs::write(dir.join("valid.hwp"), &bytes).unwrap();
    let mut ole = cfb::CompoundFile::open(std::io::Cursor::new(bytes)).unwrap();
    {
        let mut section = ole.open_stream("BodyText/Section0").unwrap();
        section.seek(SeekFrom::End(0)).unwrap();
        section.write_all(&[0x43]).unwrap();
    }
    std::fs::write(dir.join("broken.hwp"), ole.into_inner().into_inner()).unwrap();
    let out = dupey()
        .arg("compare")
        .arg(dir.join("valid.hwp"))
        .arg(dir.join("broken.hwp"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let v = scan_json(&dir);
    assert_eq!(v["files"].as_array().unwrap().len(), 1);
    assert!(v["families"].as_array().unwrap().is_empty());
    assert_eq!(v["errors"].as_array().unwrap().len(), 1);
    assert!(v["errors"][0]["error"]
        .as_str()
        .unwrap()
        .contains("truncated record header"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn whitespace_only_copies_use_byte_hash_in_all_commands() {
    let dir = fixture_dir(
        "whitespace-exact",
        &[("a.txt", " \n"), ("b.txt", " \n"), ("c.txt", "\t")],
    );
    let v = scan_json(&dir);
    assert_eq!(v["families"].as_array().unwrap().len(), 1);
    assert_eq!(v["families"][0]["relation"], "exact");
    assert_eq!(v["families"][0]["files"].as_array().unwrap().len(), 2);
    for file in v["files"].as_array().unwrap() {
        assert!(file["fuzzy"].is_null());
        let path = file["path"].as_str().unwrap();
        let hash = dupey_core::byte_hash_hex(&std::fs::read(path).unwrap());
        assert_eq!(file["content_hash"], hash);
        let out = dupey().arg("fingerprint").arg(path).output().unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("exact\t{hash}")));
    }
    let out = dupey()
        .arg("compare")
        .arg(dir.join("a.txt"))
        .arg(dir.join("b.txt"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("exact_equal\ttrue"));
    assert!(text.contains("near_score\t0.0000"));
    assert!(text.contains("jaccard\t0.0000"));
    let _ = std::fs::remove_dir_all(dir);
}

const PROPOSAL: &str =
    "프로젝트 제안서\n\n1. 배경\n본 제안은 2026년 하반기 사무 자동화 도입을 위한 것이다. \
     현재 팀은 문서가 폴더에 흩어져 있고 최신본을 찾기 어렵다.\n\n2. 범위\n문서 수집, \
     중복 정리, 검색, 권한은 1단계 범위에 포함하지 않는다.\n\n3. 일정\n킥오프는 9월 1일, \
     파일럿은 10월 말까지 진행한다.\n\n4. 예산\n예상 비용은 3,200만 원이다.\n";

#[test]
fn scan_json_contract_shape() {
    let edited = PROPOSAL.replace("3,200만 원", "3,500만 원");
    let dir = fixture_dir(
        "contract",
        &[
            ("제안서.docx.txt", PROPOSAL),
            ("제안서_최종.md", &edited),
            ("메모.txt", "내일 회의실 예약하기"),
        ],
    );
    let v = scan_json(&dir);

    assert!(v["files"].is_array());
    assert!(v["families"].is_array());
    let file = &v["files"][0];
    for key in ["path", "format", "content_hash", "signals"] {
        assert!(file.get(key).is_some(), "file missing {key}");
    }
    assert!(
        file.get("fuzzy").is_none(),
        "fuzzy MinHash must be omitted by default: {file}"
    );
    let family = &v["families"][0];
    for key in ["id", "files", "relation", "pick"] {
        assert!(family.get(key).is_some(), "family missing {key}");
    }
    let pick = &family["pick"];
    assert!(pick["ranked"].is_array());
    assert!(pick["confidence"].is_number());
    assert!(pick["ranked"][0]["reasons"].is_array());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_json_omits_fuzzy_by_default_and_includes_it_with_flag() {
    let edited = PROPOSAL.replace("3,200만 원", "3,500만 원");
    let dir = fixture_dir(
        "omit-fuzzy",
        &[
            ("제안서.txt", PROPOSAL),
            ("제안서_최종.md", &edited),
            ("빈문서.txt", "   \n"),
        ],
    );

    let raw_out = dupey()
        .args(["scan", dir.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(raw_out.status.success());
    let raw_str = String::from_utf8(raw_out.stdout).unwrap();
    assert_eq!(
        raw_str.lines().count(),
        1,
        "default scan --json should emit compact JSON"
    );
    let default_v: serde_json::Value = serde_json::from_str(&raw_str).unwrap();
    assert_eq!(default_v["families"].as_array().unwrap().len(), 1);
    for file in default_v["files"].as_array().unwrap() {
        assert!(
            file.get("fuzzy").is_none(),
            "default scan --json must omit fuzzy: {file}"
        );
    }

    let with_fuzzy = scan_json_with(&dir, &["--include-fuzzy"]);
    assert_eq!(with_fuzzy["families"].as_array().unwrap().len(), 1);
    for file in with_fuzzy["files"].as_array().unwrap() {
        let path = file["path"].as_str().unwrap();
        if path.ends_with("빈문서.txt") {
            assert!(
                file.get("fuzzy").is_none(),
                "empty doc has no fuzzy: {file}"
            );
        } else {
            let fuzzy = file["fuzzy"].as_array().expect("text doc has fuzzy array");
            assert_eq!(fuzzy.len(), 128);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_rejects_nonexistent_directory() {
    let dir = std::env::temp_dir().join("dupey-cli-does-not-exist");
    let _ = std::fs::remove_dir_all(&dir);

    let out = dupey().arg("scan").arg(&dir).output().unwrap();

    assert!(!out.status.success(), "missing scan path must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("scan path does not exist"),
        "unexpected error: {stderr}"
    );
}

#[test]
fn scan_finds_near_family_and_picks_newer_mtime() {
    let edited = PROPOSAL.replace("3,200만 원", "3,500만 원");
    let dir = fixture_dir(
        "near",
        &[
            ("제안서.txt", PROPOSAL),
            ("제안서_최종.txt", &edited),
            ("무관.txt", "오늘 점심은 김치찌개다. 산책을 하고 일찍 잔다."),
        ],
    );
    set_mtime(&dir.join("제안서_최종.txt"), 1_700_000_000);
    set_mtime(&dir.join("제안서.txt"), 1_800_000_000);
    let v = scan_json(&dir);
    let families = v["families"].as_array().unwrap();
    assert_eq!(families.len(), 1);
    let fam = &families[0];
    assert_eq!(fam["files"].as_array().unwrap().len(), 2);
    assert_eq!(fam["relation"], "near");
    let pick = fam["pick"]["ranked"][0]["path"].as_str().unwrap();
    assert!(
        pick.ends_with("제안서.txt"),
        "pick must follow mtime, not 최종 token: {pick}"
    );
    let reasons = fam["pick"]["ranked"][0]["reasons"].as_array().unwrap();
    assert!(
        reasons.iter().all(|r| r["name"] != "filename"),
        "filename must not rank: {reasons:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_exact_duplicate_group() {
    let dir = fixture_dir(
        "exact",
        &[("보고서.txt", PROPOSAL), ("보고서 사본.txt", PROPOSAL)],
    );
    let v = scan_json(&dir);
    let families = v["families"].as_array().unwrap();
    assert_eq!(families.len(), 1);
    assert_eq!(families[0]["relation"], "exact");
    let _ = std::fs::remove_dir_all(&dir);
}

fn noise(seed: u64, lines: usize) -> String {
    const SYLLABLES: &[char] = &[
        '가', '나', '다', '라', '마', '바', '사', '아', '자', '차', '카', '타', '파', '하', '거',
        '너', '더', '러', '머', '버', '서', '어', '저', '처', '커', '터', '퍼', '허',
    ];
    let mut state = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(7);
    let mut out = String::new();
    for _ in 0..lines {
        for _ in 0..40 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            out.push(SYLLABLES[(state >> 33) as usize % SYLLABLES.len()]);
        }
        out.push('\n');
    }
    out
}

fn template_siblings() -> Vec<(String, String)> {
    let boilerplate = noise(1, 93);
    (0..2)
        .map(|i| {
            (
                format!("양식_{i}.txt"),
                format!("{boilerplate}{}", noise(100 + i as u64, 7)),
            )
        })
        .collect()
}

#[test]
fn scan_keeps_template_siblings_out_of_one_family() {
    let siblings = template_siblings();
    let files: Vec<(&str, &str)> = siblings
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    let dir = fixture_dir("template-siblings", &files);

    let v = scan_json(&dir);
    assert!(
        v["families"].as_array().unwrap().is_empty(),
        "shared-template siblings must not merge at the default contains gate: {v}"
    );

    let relaxed = scan_json_with(&dir, &["--contains-threshold", "0.90"]);
    assert_eq!(
        relaxed["families"].as_array().unwrap().len(),
        1,
        "lowering only the contains threshold must merge them: {relaxed}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_exposes_thresholds_and_join_evidence() {
    let draft = noise(7, 40);
    let final_doc = format!("{draft}{}", noise(8, 40));
    let dir = fixture_dir(
        "evidence",
        &[("계획_초안.txt", &draft), ("계획_최종.txt", &final_doc)],
    );
    let v = scan_json(&dir);

    assert_eq!(v["threshold"], 0.90, "near threshold stays reported: {v}");
    assert_eq!(v["contains_threshold"], 0.96, "{v}");

    let family = &v["families"][0];
    let edges = family["edges"].as_array().expect("family exposes edges");
    assert_eq!(edges.len(), 1, "{edges:?}");
    let edge = &edges[0];
    assert_eq!(edge["relation"], "contains");
    assert!(
        edge["a"].as_str().unwrap().ends_with("계획_최종.txt"),
        "a is the container: {edge}"
    );
    assert!(
        edge["b"].as_str().unwrap().ends_with("계획_초안.txt"),
        "b is the contained: {edge}"
    );
    assert!(edge["containment"].as_f64().unwrap() >= 0.96, "{edge}");
    assert!(edge["jaccard"].as_f64().unwrap() < 0.90, "{edge}");

    for member in family["members"].as_array().unwrap() {
        assert_eq!(member["relation"], "contains", "{member}");
        let joined = member["joined_with"].as_str().expect("joined_with is set");
        assert_ne!(joined, member["path"].as_str().unwrap());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_labels_split_relations_as_mixed() {
    let draft = noise(7, 40);
    let final_doc = format!("{draft}{}", noise(8, 40));
    let edited = draft.replacen('가', "나", 3);
    let dir = fixture_dir(
        "mixed",
        &[
            ("계획_초안.txt", &draft),
            ("계획_최종.txt", &final_doc),
            ("계획_초안_수정.txt", &edited),
        ],
    );
    let v = scan_json(&dir);
    let family = &v["families"][0];
    assert_eq!(
        family["relation"], "mixed",
        "a family joined by two relations must not be folded into one: {family}"
    );
    let relations: Vec<&str> = family["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["relation"].as_str().unwrap())
        .collect();
    assert!(relations.contains(&"near"), "{relations:?}");
    assert!(relations.contains(&"contains"), "{relations:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_groups_byte_identical_empty_pdfs() {
    let dir = fixture_dir("empty-pdf-exact", &[("scan-a.pdf", "")]);
    std::fs::write(dir.join("scan-a.pdf"), empty_page_pdf()).unwrap();
    std::fs::copy(dir.join("scan-a.pdf"), dir.join("scan-b.pdf")).unwrap();

    let v = scan_json(&dir);
    let families = v["families"].as_array().unwrap();
    assert_eq!(families.len(), 1, "{v}");
    assert_eq!(families[0]["relation"], "exact");
    assert_eq!(families[0]["files"].as_array().unwrap().len(), 2);
    assert!(v["files"]
        .as_array()
        .unwrap()
        .iter()
        .all(|file| file["fuzzy"].is_null()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fingerprint_and_compare_still_work() {
    let dir = fixture_dir("basic", &[("a.txt", PROPOSAL)]);
    let out = dupey()
        .args(["fingerprint"])
        .arg(dir.join("a.txt"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("exact\t"), "{stdout}");
    assert!(
        stdout.contains("modified\t"),
        "fingerprint shows meta: {stdout}"
    );

    let out = dupey()
        .args(["compare"])
        .arg(dir.join("a.txt"))
        .arg(dir.join("a.txt"))
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("exact_equal\ttrue"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_skips_default_vendor_dirs() {
    let dir = fixture_dir(
        "skip-vendor",
        &[
            ("제안서.txt", PROPOSAL),
            ("docs/메모.txt", "내일 회의실 예약하기\n"),
            ("node_modules/pkg/LICENSE.md", "MIT License\n"),
            (".git/README.md", "git readme\n"),
            ("build/junk.txt", "build artifact\n"),
            ("my_build_notes/keep.txt", "not a vendor dir\n"),
        ],
    );
    let paths = scanned_paths(&scan_json(&dir));
    assert!(paths.iter().any(|p| p.ends_with("제안서.txt")), "{paths:?}");
    assert!(paths.iter().any(|p| p.ends_with("메모.txt")), "{paths:?}");
    assert!(
        paths.iter().any(|p| p.ends_with("keep.txt")),
        "substring build must not skip my_build_notes: {paths:?}"
    );
    assert!(
        paths.iter().all(|p| !p.contains("/node_modules/")),
        "{paths:?}"
    );
    assert!(paths.iter().all(|p| !p.contains("/.git/")), "{paths:?}");
    assert!(paths.iter().all(|p| !p.contains("/build/")), "{paths:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_skips_jikji_index_and_root_maps() {
    let dir = fixture_dir(
        "skip-jikji",
        &[
            ("제안서.txt", PROPOSAL),
            ("jikji_notes/메모.md", "직지 관련 회의 메모\n"),
            (".jikji/doc_text/sha256_deadbeef.txt", PROPOSAL),
            (".jikji/agent_map.md", "# Agent Map\n"),
            (".jikji/wiki/index.md", "# Agent Map\n"),
            (".jikji_agent_map.md", "# Agent Map\n"),
            ("000_JIKJI_AGENT_MAP.md", "# Agent Map\n"),
            ("sub/.jikji/doc_text/sha256_cafe.txt", PROPOSAL),
            ("sub/.jikji_agent_map.md", "# Sub Agent Map\n"),
        ],
    );
    let v = scan_json(&dir);
    let paths = scanned_paths(&v);
    assert!(paths.iter().any(|p| p.ends_with("제안서.txt")), "{paths:?}");
    assert!(
        paths
            .iter()
            .any(|p| p.ends_with("jikji_notes/메모.md") || p.ends_with("jikji_notes\\메모.md")),
        "normal folders with jikji in their name must still be scanned: {paths:?}"
    );
    assert!(
        paths
            .iter()
            .all(|p| !p.contains("/.jikji/") && !p.contains("\\.jikji\\")),
        "files inside .jikji must be skipped: {paths:?}"
    );
    assert!(
        paths
            .iter()
            .all(|p| !p.ends_with(".jikji_agent_map.md") && !p.ends_with("000_JIKJI_AGENT_MAP.md")),
        "jikji root agent maps must be skipped: {paths:?}"
    );
    assert_eq!(
        v["families"].as_array().unwrap().len(),
        0,
        "jikji extracted text must not form families with user documents: {v}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_exclude_dir_adds_names() {
    let dir = fixture_dir(
        "skip-extra",
        &[
            ("keep.txt", PROPOSAL),
            ("임시/버림.txt", PROPOSAL),
            ("백업/old.txt", PROPOSAL),
        ],
    );
    let paths = scanned_paths(&scan_json_with(
        &dir,
        &["--exclude-dir", "임시", "--exclude-dir", "./백업/"],
    ));
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert!(paths[0].ends_with("keep.txt"), "{paths:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_root_named_like_vendor_is_still_read() {
    let parent = std::env::temp_dir().join("dupey-cli-root-skip");
    let _ = std::fs::remove_dir_all(&parent);
    let dir = parent.join("node_modules");
    std::fs::create_dir_all(dir.join("nested/node_modules")).unwrap();
    std::fs::write(dir.join("inside.txt"), PROPOSAL).unwrap();
    std::fs::write(dir.join("nested/node_modules/LICENSE.md"), "MIT\n").unwrap();
    let paths = scanned_paths(&scan_json(&dir));
    assert!(
        paths.iter().any(|p| p.ends_with("inside.txt")),
        "walk root named node_modules must still be scanned: {paths:?}"
    );
    assert!(
        paths.iter().all(|p| !p.contains("/nested/node_modules/")),
        "{paths:?}"
    );
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn scan_continues_after_problem_pdf() {
    let dir = fixture_dir("pdf-error", &[("kept.txt", PROPOSAL)]);
    std::fs::write(dir.join("unsupported-korean.pdf"), unsupported_cjk_pdf()).unwrap();
    std::fs::write(dir.join("broken.pdf"), b"%PDF-1.4\nnot a document").unwrap();

    let v = scan_json(&dir);
    assert!(
        v["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"].as_str().unwrap().ends_with("kept.txt")),
        "successful files must still be emitted: {v}"
    );
    assert_eq!(v["files"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v["errors"].as_array().unwrap().len(), 1, "{v}");
    assert!(
        v["errors"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("broken.pdf"),
        "the malformed PDF must be isolated in errors[]: {v}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn padded_docx(text: &str, pad: usize) -> Vec<u8> {
    use std::io::Write;
    let paragraphs: String = text
        .lines()
        .map(|l| format!("<w:p><w:r><w:t>{l}</w:t></w:r></w:p>"))
        .collect();
    let document = format!(
        "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
         <w:body>{paragraphs}</w:body></w:document>"
    );
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("word/document.xml", opts).unwrap();
        zip.write_all(document.as_bytes()).unwrap();
        if pad > 0 {
            zip.start_file("word/media/padding.bin", opts).unwrap();
            zip.write_all(&vec![0u8; pad]).unwrap();
        }
        zip.finish().unwrap();
    }
    buf.into_inner()
}

#[test]
fn scan_merges_large_and_small_files_in_path_order() {
    const LARGE: usize = 16 << 20;
    let (t1, t2, t3) = (noise(1, 40), noise(2, 40), noise(3, 40));
    let dir = fixture_dir("size-lanes", &[("f-small.txt", &noise(4, 40))]);
    for (name, text, pad) in [
        ("a-large.docx", &t1, LARGE),
        ("b-small.docx", &t1, 0),
        ("c-large.docx", &t2, LARGE),
        ("d-large.docx", &t2, LARGE),
        ("e-large.docx", &t3, LARGE),
    ] {
        std::fs::write(dir.join(name), padded_docx(text, pad)).unwrap();
    }

    let v = scan_json(&dir);
    let names: Vec<String> = scanned_paths(&v)
        .iter()
        .map(|p| p.rsplit('/').next().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "a-large.docx",
            "b-small.docx",
            "c-large.docx",
            "d-large.docx",
            "e-large.docx",
            "f-small.txt"
        ]
    );
    let hashes: Vec<&str> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["content_hash"].as_str().unwrap())
        .collect();
    assert_eq!(hashes[0], hashes[1]);
    assert_eq!(hashes[2], hashes[3]);
    assert_ne!(hashes[0], hashes[2]);
    assert_ne!(hashes[4], hashes[0]);
    assert_ne!(hashes[4], hashes[2]);

    let mut families: Vec<Vec<String>> = v["families"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let mut files: Vec<String> = f["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap().replace('\\', "/"))
                .map(|p| p.rsplit('/').next().unwrap().to_string())
                .collect();
            files.sort();
            files
        })
        .collect();
    families.sort();
    assert_eq!(
        families,
        [
            vec!["a-large.docx", "b-small.docx"],
            vec!["c-large.docx", "d-large.docx"]
        ],
        "{v}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scan_mirrors_clusters_pre_parsed_documents_without_re_extracting_sources() {
    let dir = fixture_dir("scan-mirrors", &[]);
    let mirrors = dir.join("mirrors");
    std::fs::create_dir_all(&mirrors).unwrap();
    let src_v1 = dir.join("proposal_v1.pdf");
    let src_v2 = dir.join("proposal_v2.pdf");
    let src_copy = dir.join("proposal_copy.docx");
    let src_other = dir.join("notes.pages");
    let src_empty_a = dir.join("empty_a.bin");
    let src_empty_b = dir.join("empty_b.bin");
    std::fs::write(&src_v1, b"not-a-real-pdf-v1").unwrap();
    std::fs::write(&src_v2, b"not-a-real-pdf-v2").unwrap();
    std::fs::write(&src_copy, b"not-a-real-docx").unwrap();
    std::fs::write(&src_other, b"not-a-real-pages").unwrap();
    std::fs::write(&src_empty_a, b"identical-raw-bytes").unwrap();
    std::fs::write(&src_empty_b, b"identical-raw-bytes").unwrap();

    let mirror_v1 = mirrors.join("v1.md");
    let mirror_v2 = mirrors.join("v2.md");
    let mirror_other = mirrors.join("other.md");
    let edited = PROPOSAL.replace("3,200만 원", "3,500만 원");
    std::fs::write(&mirror_v1, format!("---\nsource: v1\n---\n{PROPOSAL}")).unwrap();
    std::fs::write(&mirror_v2, format!("---\nsource: v2\n---\n{edited}")).unwrap();
    std::fs::write(
        &mirror_other,
        "---\nsource: other\n---\n완전히 다른 메모 문서입니다.\n",
    )
    .unwrap();

    let manifest_path = dir.join("manifest.json");
    let manifest = serde_json::json!({
        "dir": dir.display().to_string(),
        "entries": [
            { "source_path": src_v1, "text_path": mirror_v1, "mtime_ns": 1_700_000_000_000_000_000_i64 },
            { "source_path": src_copy, "text_path": mirror_v1, "mtime_ns": 1_700_000_001_000_000_000_i64 },
            { "source_path": src_v2, "text_path": mirror_v2, "mtime_ns": 1_700_000_002_000_000_000_i64 },
            { "source_path": src_other, "text_path": mirror_other, "mtime_ns": 1_700_000_003_000_000_000_i64 },
            { "source_path": src_empty_a, "text_path": null },
            { "source_path": src_empty_b, "text_path": null }
        ]
    });
    std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

    let out = dupey()
        .args(["scan-mirrors", manifest_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "scan-mirrors failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["files"].as_array().unwrap().len(), 6);
    assert!(v["errors"].as_array().unwrap().is_empty());
    let families = v["families"].as_array().unwrap();
    assert_eq!(families.len(), 2, "{v}");
    let mut grouped: Vec<Vec<String>> = families
        .iter()
        .map(|f| {
            let mut names: Vec<String> = f["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    p.as_str()
                        .unwrap()
                        .replace('\\', "/")
                        .rsplit('/')
                        .next()
                        .unwrap()
                        .to_string()
                })
                .collect();
            names.sort();
            names
        })
        .collect();
    grouped.sort();
    assert_eq!(
        grouped,
        vec![
            vec!["empty_a.bin", "empty_b.bin"],
            vec!["proposal_copy.docx", "proposal_v1.pdf", "proposal_v2.pdf"],
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
