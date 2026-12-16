mod budget;
mod skip;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use dupey_core::visual::{
    self, cluster_images, ImageFingerprint, ScannedImage, DEFAULT_IMAGE_THRESHOLD,
};
use dupey_core::{
    byte_hash_file, cluster_with_config, containment, exact_hash_hex, extract, extract_size_hint,
    near_sig, near_sig_and_shingles, rank, CanonicalText, ClusterConfig, DocMeta, Format,
    MemberSignals, NearSignature, ScannedDoc, ShingleStore, Shingles, DEFAULT_CONTAINS_MIN_JACCARD,
    DEFAULT_CONTAINS_THRESHOLD, DEFAULT_NEAR_THRESHOLD,
};
use serde::{Deserialize, Serialize};

#[derive(Parser)]
#[command(
    name = "dupey",
    about = "Office document and image family detector: exact hash, MinHash / perceptual-hash near-dup, explainable latest candidate",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Extract canonical text (or decode an image) and print its fingerprint
    Fingerprint { path: PathBuf },
    /// Compare two documents (exact equality + MinHash score) or two images
    /// (pixel equality + perceptual hash distance)
    Compare { a: PathBuf, b: PathBuf },
    /// Scan a directory: extract, cluster into families, rank latest candidates
    Scan {
        dir: PathBuf,
        /// Emit the public JSON contract instead of a human summary
        #[arg(long)]
        json: bool,
        /// Exact shingle Jaccard required to join two files as `near`
        #[arg(long, default_value_t = DEFAULT_NEAR_THRESHOLD)]
        threshold: f64,
        /// Shingle containment required to join two files as `contains`.
        /// Separate from --threshold, and stricter by default: containment
        /// divides by the smaller file, so a shared template alone can fill
        /// 90% of a short document.
        #[arg(long, default_value_t = DEFAULT_CONTAINS_THRESHOLD)]
        contains_threshold: f64,
        /// Jaccard floor a `contains` pair must also clear, so a short
        /// fragment quoted by many long files cannot chain them together
        #[arg(long, default_value_t = DEFAULT_CONTAINS_MIN_JACCARD)]
        contains_min_jaccard: f64,
        /// Perceptual similarity (1 - hamming / 128) required to join two
        /// images as `near`. Pixel-identical images are always `exact`.
        #[arg(long, default_value_t = DEFAULT_IMAGE_THRESHOLD)]
        image_threshold: f64,
        /// Scan only image files: documents are neither read nor reported
        #[arg(long)]
        images_only: bool,
        /// Extra directory names to skip (folder name, not a path). Repeatable.
        /// Merged with builtins: node_modules, .git, .jikji, target, dist, build, ...
        #[arg(long = "exclude-dir", value_name = "NAME", action = clap::ArgAction::Append)]
        exclude_dir: Vec<String>,
        #[arg(long)]
        include_fuzzy: bool,
        #[arg(long)]
        threads: Option<usize>,
        #[arg(long)]
        memory_budget_mb: Option<u64>,
    },
    ScanMirrors {
        manifest: PathBuf,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = DEFAULT_NEAR_THRESHOLD)]
        threshold: f64,
        #[arg(long, default_value_t = DEFAULT_CONTAINS_THRESHOLD)]
        contains_threshold: f64,
        #[arg(long, default_value_t = DEFAULT_CONTAINS_MIN_JACCARD)]
        contains_min_jaccard: f64,
        #[arg(long)]
        include_fuzzy: bool,
        #[arg(long)]
        threads: Option<usize>,
        #[arg(long)]
        memory_budget_mb: Option<u64>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Fingerprint { path } => fingerprint(&path),
        Command::Compare { a, b } => compare(&a, &b),
        Command::Scan {
            dir,
            json,
            threshold,
            contains_threshold,
            contains_min_jaccard,
            image_threshold,
            images_only,
            exclude_dir,
            include_fuzzy,
            threads,
            memory_budget_mb,
        } => scan(
            &dir,
            json,
            ClusterConfig {
                near_threshold: threshold,
                contains_threshold,
                contains_min_jaccard,
            },
            image_threshold,
            images_only,
            &exclude_dir,
            include_fuzzy,
            threads,
            memory_budget_mb,
        ),
        Command::ScanMirrors {
            manifest,
            json,
            threshold,
            contains_threshold,
            contains_min_jaccard,
            include_fuzzy,
            threads,
            memory_budget_mb,
        } => scan_mirrors(
            &manifest,
            json,
            ClusterConfig {
                near_threshold: threshold,
                contains_threshold,
                contains_min_jaccard,
            },
            include_fuzzy,
            threads,
            memory_budget_mb,
        ),
    }
}

fn is_image(path: &Path) -> bool {
    Format::from_path(path).is_some_and(Format::is_image)
}

fn image_fingerprint(path: &Path) -> Result<ImageFingerprint> {
    visual::fingerprint(path).with_context(|| format!("decode {}", path.display()))
}

fn refuse_placeholder(path: &Path) -> Result<()> {
    if std::fs::metadata(path).is_ok_and(|m| skip::is_cloud_placeholder(path, &m)) {
        anyhow::bail!(
            "{} is a cloud placeholder (its data is not on this device); \
             make it available offline first",
            path.display()
        );
    }
    Ok(())
}

fn fingerprint(path: &Path) -> Result<()> {
    refuse_placeholder(path)?;
    if is_image(path) {
        let fp = image_fingerprint(path)?;
        println!("path\t{}", path.display());
        println!(
            "format\t{:?}",
            Format::from_path(path).expect("checked above")
        );
        println!("width\t{}", fp.width);
        println!("height\t{}", fp.height);
        println!("exact\t{}", fp.exact_hash);
        match fp.hash {
            Some(h) => println!("image_hash\t{}", h.to_hex()),
            None => println!("image_hash\t-"),
        }
        return Ok(());
    }
    let canon = extract(path).with_context(|| format!("extract {}", path.display()))?;
    let sig = near_sig(&canon.text);
    println!("path\t{}", canon.path.display());
    println!("format\t{:?}", canon.format);
    println!("chars\t{}", canon.text.chars().count());
    println!("exact\t{}", comparison_hash(&canon)?);
    println!("minhash_width\t{}", sig.values.len());
    match &canon.meta.modified {
        Some(t) => println!("modified\t{t}"),
        None => println!("modified\t-"),
    }
    match canon.meta.revision {
        Some(r) => println!("revision\t{r}"),
        None => println!("revision\t-"),
    }
    Ok(())
}

fn comparison_hash(canon: &CanonicalText) -> Result<String> {
    if canon.text.trim().is_empty() {
        byte_hash_file(&canon.path).with_context(|| format!("read {}", canon.path.display()))
    } else {
        Ok(exact_hash_hex(&canon.text))
    }
}

fn compare_images(a: &Path, b: &Path) -> Result<()> {
    let (fa, fb) = (image_fingerprint(a)?, image_fingerprint(b)?);
    println!("a\t{}", a.display());
    println!("b\t{}", b.display());
    println!("exact_equal\t{}", fa.exact_hash == fb.exact_hash);
    match (fa.hash, fb.hash) {
        (Some(ha), Some(hb)) => {
            println!("hamming\t{}", ha.distance(hb));
            println!("similarity\t{:.4}", ha.similarity(hb));
        }
        _ => {
            println!("hamming\t-");
            println!("similarity\t0.0000");
        }
    }
    Ok(())
}

fn compare(a: &Path, b: &Path) -> Result<()> {
    refuse_placeholder(a)?;
    refuse_placeholder(b)?;
    match (is_image(a), is_image(b)) {
        (true, true) => return compare_images(a, b),
        (false, false) => {}
        _ => anyhow::bail!(
            "cannot compare an image with a document: {} vs {}",
            a.display(),
            b.display()
        ),
    }
    let ca = extract(a).with_context(|| format!("extract {}", a.display()))?;
    let cb = extract(b).with_context(|| format!("extract {}", b.display()))?;
    let ha = comparison_hash(&ca)?;
    let hb = comparison_hash(&cb)?;
    let sa = dupey_core::shingles(&ca.text);
    let sb = dupey_core::shingles(&cb.text);
    let comparable = !sa.is_empty() && !sb.is_empty();
    let near = if comparable {
        dupey_core::score(&near_sig(&ca.text), &near_sig(&cb.text))
    } else {
        0.0
    };
    let jaccard = if comparable {
        dupey_core::exact_jaccard(&sa, &sb)
    } else {
        0.0
    };
    let a_in_b = containment(&sb, &sa);
    let b_in_a = containment(&sa, &sb);
    println!("a\t{}", a.display());
    println!("b\t{}", b.display());
    println!("exact_equal\t{}", ha == hb);
    println!("near_score\t{near:.4}");
    println!("jaccard\t{jaccard:.4}");
    println!("containment_a_in_b\t{a_in_b:.4}");
    println!("containment_b_in_a\t{b_in_a:.4}");
    Ok(())
}

#[derive(Serialize)]
struct FileEntry<'a> {
    path: String,
    format: Format,
    content_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fuzzy: Option<&'a [u64]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_hash: Option<String>,
    signals: FileSignals,
}

#[derive(Serialize)]
struct FileSignals {
    chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    modified: Option<String>,
    revision: Option<u32>,
    fs_mtime: Option<String>,
}

#[derive(Serialize)]
struct ErrorEntry {
    path: String,
    error: String,
}

#[derive(Serialize)]
struct SkippedEntry {
    path: String,
    reason: &'static str,
}

#[derive(Serialize)]
struct FamilyOut {
    id: u32,
    relation: dupey_core::FamilyLabel,
    files: Vec<String>,
    members: Vec<dupey_core::FamilyMember>,
    edges: Vec<dupey_core::FamilyEdge>,
    pick: PickOut,
}

#[derive(Serialize)]
struct PickOut {
    ranked: Vec<dupey_core::RankedMember>,
    reasons: Vec<dupey_core::RankSignal>,
    confidence: f64,
}

#[derive(Serialize)]
struct ScanOut<'a> {
    dir: String,
    threshold: f64,
    contains_threshold: f64,
    contains_min_jaccard: f64,
    image_threshold: f64,
    files: Vec<FileEntry<'a>>,
    families: Vec<FamilyOut>,
    errors: Vec<ErrorEntry>,
    skipped: Vec<SkippedEntry>,
}

struct DocInfo {
    path: PathBuf,
    format: Format,
    meta: DocMeta,
}

struct PreparedScan {
    info: DocInfo,
    fs_mtime: Option<jiff::Timestamp>,
    content: Content,
}

enum Content {
    Text {
        exact_hash: String,
        byte_hash: Option<String>,
        has_text: bool,
        sig: NearSignature,
        shingles: Shingles,
        chars: usize,
    },
    Image(ImageFingerprint),
}

enum PrepareError {
    File(dupey_core::Error),
    Store(std::io::Error),
}

impl From<dupey_core::Error> for PrepareError {
    fn from(e: dupey_core::Error) -> Self {
        Self::File(e)
    }
}

const TRANSIENT_BYTES_PER_HINT_BYTE: u64 = 12;
const MIB: u64 = 1 << 20;

fn default_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    if cores <= 4 {
        1
    } else if cores <= 8 {
        2
    } else {
        (cores / 3).clamp(2, 4)
    }
}

fn default_memory_budget_bytes() -> u64 {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    if cores <= 4 {
        256 * MIB
    } else {
        512 * MIB
    }
}

fn resolve_threads(requested: Option<usize>) -> usize {
    requested.unwrap_or_else(default_threads).max(1)
}

fn resolve_memory_budget_bytes(requested_mb: Option<u64>) -> u64 {
    requested_mb
        .map(|mb| mb.max(32).saturating_mul(MIB))
        .unwrap_or_else(default_memory_budget_bytes)
}

fn build_thread_pool(threads: usize) -> Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .context("initializing worker thread pool")
}

fn transient_estimate(path: &Path) -> u64 {
    if is_image(path) {
        visual::decode_cost(path)
    } else {
        extract_size_hint(path)
            .max(1)
            .saturating_mul(TRANSIENT_BYTES_PER_HINT_BYTE)
    }
}

fn mirror_transient_estimate(entry: &MirrorManifestEntry) -> u64 {
    let bytes = entry
        .text_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    bytes.max(1).saturating_mul(4)
}

fn prepare(path: &Path, store: &Arc<ShingleStore>) -> Result<PreparedScan, PrepareError> {
    let fs_mtime = fs_mtime(path);
    if let Some(format) = Format::from_path(path).filter(|f| f.is_image()) {
        let fp = visual::fingerprint(path)?;
        return Ok(PreparedScan {
            info: DocInfo {
                path: path.to_path_buf(),
                format,
                meta: DocMeta::default(),
            },
            fs_mtime,
            content: Content::Image(fp),
        });
    }
    let canon = extract(path)?;
    let byte_hash = if canon.text.trim().is_empty() {
        Some(
            byte_hash_file(path).map_err(|source| dupey_core::Error::Io {
                path: path.to_path_buf(),
                source,
            })?,
        )
    } else {
        None
    };
    let exact_hash = exact_hash_hex(&canon.text);
    let (sig, raw_shingles) = near_sig_and_shingles(&canon.text);
    let chars = canon.text.chars().count();
    let info = DocInfo {
        path: canon.path,
        format: canon.format,
        meta: canon.meta,
    };
    drop(canon.text);
    let shingles = Shingles::stored(raw_shingles, store).map_err(PrepareError::Store)?;
    let has_text = !shingles.is_empty();
    Ok(PreparedScan {
        info,
        fs_mtime,
        content: Content::Text {
            exact_hash,
            byte_hash,
            has_text,
            sig,
            shingles,
            chars,
        },
    })
}

fn fs_mtime(path: &Path) -> Option<jiff::Timestamp> {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| jiff::SignedDuration::try_from(d).ok())
        .and_then(|d| jiff::Timestamp::from_duration(d).ok())
}

fn prepare_all(
    paths: &[PathBuf],
    store: &Arc<ShingleStore>,
    budget_bytes: u64,
) -> Vec<Result<PreparedScan, PrepareError>> {
    use rayon::prelude::*;
    let budget = budget::MemoryBudget::new(budget_bytes);
    paths
        .par_iter()
        .map(|path| {
            let cost = transient_estimate(path);
            let _permit = budget.acquire(cost);
            prepare(path, store)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn scan(
    dir: &Path,
    json: bool,
    config: ClusterConfig,
    image_threshold: f64,
    images_only: bool,
    extra_exclude: &[String],
    include_fuzzy: bool,
    threads: Option<usize>,
    memory_budget_mb: Option<u64>,
) -> Result<()> {
    anyhow::ensure!(dir.exists(), "scan path does not exist: {}", dir.display());

    let t0 = std::time::Instant::now();
    let mut errors: Vec<ErrorEntry> = Vec::new();

    let skip = skip::skip_set(extra_exclude);
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut skipped: Vec<SkippedEntry> = Vec::new();
    let mut skipped_dirs: Vec<SkippedEntry> = Vec::new();
    let mut walk_errors: Vec<ErrorEntry> = Vec::new();
    for entry in walkdir::WalkDir::new(dir).into_iter().filter_entry(|e| {
        if skip::should_skip_dir(e.file_name(), e.file_type().is_dir(), e.depth(), &skip) {
            return false;
        }
        if skip::is_cloud_placeholder_dir(e) {
            skipped_dirs.push(SkippedEntry {
                path: e.path().display().to_string(),
                reason: "cloud_placeholder_folder",
            });
            return false;
        }
        true
    }) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                walk_errors.push(ErrorEntry {
                    path: e
                        .path()
                        .map_or_else(|| dir.display().to_string(), |p| p.display().to_string()),
                    error: e.to_string(),
                });
                continue;
            }
        };
        if entry.file_type().is_file()
            && !skip::should_skip_file(entry.file_name())
            && Format::from_path(entry.path()).is_some_and(|f| !images_only || f.is_image())
        {
            if entry
                .metadata()
                .is_ok_and(|m| skip::is_cloud_placeholder(entry.path(), &m))
            {
                skipped.push(SkippedEntry {
                    path: entry.path().display().to_string(),
                    reason: "cloud_placeholder",
                });
            } else {
                paths.push(entry.path().to_path_buf());
            }
        }
    }
    paths.sort();
    skipped.extend(skipped_dirs);
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    walk_errors.sort_by(|a, b| a.path.cmp(&b.path));
    errors.extend(walk_errors);

    let pool = build_thread_pool(resolve_threads(threads))?;
    let budget_bytes = resolve_memory_budget_bytes(memory_budget_mb);
    let store = Arc::new(ShingleStore::temp().context("creating the temporary shingle store")?);
    pool.install(|| {
        let results = prepare_all(&paths, &store, budget_bytes);
        let mut prepared_rows = Vec::with_capacity(paths.len());
        for (path, result) in paths.into_iter().zip(results) {
            prepared_rows.push((path, result));
        }
        emit_scan(
            dir.display().to_string(),
            prepared_rows,
            errors,
            skipped,
            t0,
            json,
            config,
            image_threshold,
            include_fuzzy,
        )
    })
}

#[derive(Deserialize)]
struct MirrorManifest {
    #[serde(default)]
    dir: String,
    entries: Vec<MirrorManifestEntry>,
}

#[derive(Deserialize)]
struct MirrorManifestEntry {
    source_path: PathBuf,
    #[serde(default)]
    text_path: Option<PathBuf>,
    #[serde(default)]
    mtime_ns: Option<i128>,
    #[serde(default)]
    byte_hash: Option<String>,
}

fn strip_frontmatter(raw: &str) -> &str {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let rest = if let Some(after) = trimmed.strip_prefix("---\n") {
        after
    } else if let Some(after) = trimmed.strip_prefix("---\r\n") {
        after
    } else {
        return trimmed;
    };
    if let Some(idx) = rest.find("\n---") {
        let after_marker = &rest[idx + 4..];
        if let Some(after_nl) = after_marker.strip_prefix('\n') {
            return after_nl;
        }
        if let Some(after_crlf) = after_marker.strip_prefix("\r\n") {
            return after_crlf;
        }
        if after_marker.is_empty() {
            return "";
        }
    }
    trimmed
}

fn normalize_mirror_text(raw: &str) -> String {
    let body = strip_frontmatter(raw);
    if body.contains('\r') {
        body.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        body.to_owned()
    }
}

fn mtime_from_ns(mtime_ns: Option<i128>, source_path: &Path) -> Option<jiff::Timestamp> {
    mtime_ns
        .and_then(|ns| jiff::Timestamp::from_nanosecond(ns).ok())
        .or_else(|| fs_mtime(source_path))
}

fn prepare_mirror(
    entry: &MirrorManifestEntry,
    store: &Arc<ShingleStore>,
) -> Result<PreparedScan, PrepareError> {
    let fs_mtime = mtime_from_ns(entry.mtime_ns, &entry.source_path);
    let format = Format::from_path(&entry.source_path)
        .filter(|f| !f.is_image())
        .unwrap_or(Format::Txt);
    let text = match &entry.text_path {
        Some(text_path) => {
            let raw =
                std::fs::read_to_string(text_path).map_err(|source| dupey_core::Error::Io {
                    path: text_path.clone(),
                    source,
                })?;
            normalize_mirror_text(&raw)
        }
        None => String::new(),
    };
    let byte_hash = if text.trim().is_empty() {
        if let Some(hash) = &entry.byte_hash {
            Some(hash.clone())
        } else {
            Some(
                byte_hash_file(&entry.source_path).map_err(|source| dupey_core::Error::Io {
                    path: entry.source_path.clone(),
                    source,
                })?,
            )
        }
    } else {
        None
    };
    let exact_hash = exact_hash_hex(&text);
    let (sig, raw_shingles) = near_sig_and_shingles(&text);
    let chars = text.chars().count();
    drop(text);
    let shingles = Shingles::stored(raw_shingles, store).map_err(PrepareError::Store)?;
    let has_text = !shingles.is_empty();
    Ok(PreparedScan {
        info: DocInfo {
            path: entry.source_path.clone(),
            format,
            meta: DocMeta::default(),
        },
        fs_mtime,
        content: Content::Text {
            exact_hash,
            byte_hash,
            has_text,
            sig,
            shingles,
            chars,
        },
    })
}

fn scan_mirrors(
    manifest_path: &Path,
    json: bool,
    config: ClusterConfig,
    include_fuzzy: bool,
    threads: Option<usize>,
    memory_budget_mb: Option<u64>,
) -> Result<()> {
    use rayon::prelude::*;
    let t0 = std::time::Instant::now();
    let raw = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading mirror manifest {}", manifest_path.display()))?;
    let mut manifest: MirrorManifest = serde_json::from_str(&raw)
        .with_context(|| format!("parsing mirror manifest {}", manifest_path.display()))?;
    drop(raw);
    manifest
        .entries
        .sort_by(|a, b| a.source_path.cmp(&b.source_path));
    let pool = build_thread_pool(resolve_threads(threads))?;
    let budget = budget::MemoryBudget::new(resolve_memory_budget_bytes(memory_budget_mb));
    let store = Arc::new(ShingleStore::temp().context("creating the temporary shingle store")?);
    let dir = if manifest.dir.is_empty() {
        manifest_path.display().to_string()
    } else {
        manifest.dir
    };
    pool.install(|| {
        let prepared: Vec<(PathBuf, Result<PreparedScan, PrepareError>)> = manifest
            .entries
            .par_iter()
            .map(|entry| {
                let cost = mirror_transient_estimate(entry);
                let _permit = budget.acquire(cost);
                (entry.source_path.clone(), prepare_mirror(entry, &store))
            })
            .collect();
        emit_scan(
            dir,
            prepared,
            Vec::new(),
            Vec::new(),
            t0,
            json,
            config,
            DEFAULT_IMAGE_THRESHOLD,
            include_fuzzy,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_scan(
    dir: String,
    prepared: Vec<(PathBuf, Result<PreparedScan, PrepareError>)>,
    mut errors: Vec<ErrorEntry>,
    skipped: Vec<SkippedEntry>,
    t0: std::time::Instant,
    json: bool,
    config: ClusterConfig,
    image_threshold: f64,
    include_fuzzy: bool,
) -> Result<()> {
    let mut file_rows: Vec<(FileEntry<'static>, Option<usize>)> = Vec::new();
    let mut docs: Vec<ScannedDoc> = Vec::new();
    let mut images: Vec<ScannedImage> = Vec::new();
    let mut metas: Vec<(DocInfo, Option<jiff::Timestamp>)> = Vec::new();
    for (path, result) in prepared {
        match result {
            Ok(PreparedScan {
                info,
                fs_mtime,
                content,
            }) => {
                let mut signals = FileSignals {
                    chars: None,
                    width: None,
                    height: None,
                    modified: info.meta.modified.map(|t| t.to_string()),
                    revision: info.meta.revision,
                    fs_mtime: fs_mtime.map(|t| t.to_string()),
                };
                let (content_hash, image_hash, doc_index) = match content {
                    Content::Text {
                        exact_hash,
                        byte_hash,
                        has_text,
                        sig,
                        shingles,
                        chars,
                    } => {
                        signals.chars = Some(chars);
                        let content_hash = byte_hash.clone().unwrap_or_else(|| exact_hash.clone());
                        docs.push(match byte_hash {
                            Some(byte_hash) => ScannedDoc::from_precomputed_with_byte_hash(
                                info.path.clone(),
                                byte_hash.clone(),
                                byte_hash,
                                sig,
                                shingles,
                            ),
                            None => ScannedDoc::from_precomputed(
                                info.path.clone(),
                                exact_hash,
                                sig,
                                shingles,
                            ),
                        });
                        (content_hash, None, has_text.then_some(docs.len() - 1))
                    }
                    Content::Image(fp) => {
                        signals.width = Some(fp.width);
                        signals.height = Some(fp.height);
                        images.push(ScannedImage::new(info.path.clone(), &fp));
                        (fp.exact_hash, fp.hash.map(|h| h.to_hex()), None)
                    }
                };
                file_rows.push((
                    FileEntry {
                        path: info.path.display().to_string(),
                        format: info.format,
                        content_hash,
                        fuzzy: None,
                        image_hash,
                        signals,
                    },
                    doc_index,
                ));
                metas.push((info, fs_mtime));
            }
            Err(PrepareError::File(e)) => errors.push(ErrorEntry {
                path: path.display().to_string(),
                error: e.to_string(),
            }),
            Err(PrepareError::Store(e)) => {
                return Err(e).context("writing shingles to the temporary shingle store");
            }
        }
    }

    if std::env::var_os("DUPEY_TIMING").is_some() {
        eprintln!("extract+sig: {:?}", t0.elapsed());
    }
    let t_cluster = std::time::Instant::now();
    let mut families = cluster_with_config(&docs, &config);
    if std::env::var_os("DUPEY_TIMING").is_some() {
        eprintln!("cluster: {:?}", t_cluster.elapsed());
    }
    let t_images = std::time::Instant::now();
    let image_families = cluster_images(&images, image_threshold);
    if std::env::var_os("DUPEY_TIMING").is_some() {
        eprintln!("cluster images: {:?}", t_images.elapsed());
    }
    let id_offset = families.len() as u32;
    families.extend(image_families.into_iter().map(|mut f| {
        f.id += id_offset;
        f
    }));

    let meta_of: std::collections::HashMap<&Path, &(DocInfo, Option<jiff::Timestamp>)> =
        metas.iter().map(|m| (m.0.path.as_path(), m)).collect();
    let mut family_out = Vec::new();
    for fam in families {
        let signals: Vec<MemberSignals> = fam
            .members
            .iter()
            .map(|m| {
                let (canon, fs_mtime) = meta_of
                    .get(m.path.as_path())
                    .map(|(c, t)| (c, *t))
                    .expect("family member must come from scanned files");
                MemberSignals {
                    path: m.path.clone(),
                    internal_modified: canon.meta.modified,
                    fs_mtime,
                }
            })
            .collect();
        let ranking = rank(fam.id, &signals);
        family_out.push(FamilyOut {
            id: fam.id,
            relation: fam.label(),
            files: fam
                .members
                .iter()
                .map(|m| m.path.display().to_string())
                .collect(),
            members: fam.members,
            edges: fam.edges,
            pick: PickOut {
                reasons: ranking
                    .ranked
                    .first()
                    .map(|r| r.reasons.clone())
                    .unwrap_or_default(),
                ranked: ranking.ranked,
                confidence: ranking.confidence,
            },
        });
    }

    let files: Vec<FileEntry<'_>> = file_rows
        .into_iter()
        .map(|(row, doc_index)| {
            let mut row: FileEntry<'_> = row;
            if include_fuzzy {
                row.fuzzy = doc_index.map(|i| docs[i].sig.values.as_slice());
            }
            row
        })
        .collect();

    let out = ScanOut {
        dir,
        threshold: config.near_threshold,
        contains_threshold: config.contains_threshold,
        contains_min_jaccard: config.contains_min_jaccard,
        image_threshold,
        files,
        families: family_out,
        errors,
        skipped,
    };

    if json {
        let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
        serde_json::to_writer(&mut stdout, &out)?;
        writeln!(stdout)?;
        stdout.flush()?;
    } else {
        println!("scanned {}\t{} files", out.dir, out.files.len());
        for e in &out.errors {
            println!("error\t{}\t{}", e.path, e.error);
        }
        let skipped_folders = out
            .skipped
            .iter()
            .filter(|s| s.reason == "cloud_placeholder_folder")
            .count();
        let skipped_files = out.skipped.len() - skipped_folders;
        if skipped_files > 0 {
            println!("skipped {skipped_files} cloud placeholder file(s) (not downloaded)");
        }
        if skipped_folders > 0 {
            println!("skipped {skipped_folders} cloud placeholder folder(s) (listing not fetched)");
        }
        for f in &out.families {
            println!(
                "family #{}\t{:?}\t{} files\tconfidence {:.2}",
                f.id,
                f.relation,
                f.files.len(),
                f.pick.confidence
            );
            for m in &f.members {
                match (&m.joined_with, m.jaccard, m.containment) {
                    (Some(other), None, None) if m.hamming.is_some() => println!(
                        "  {}\t{:?}\thamming {}\tsimilarity {:.3}\tvs {}",
                        m.path.display(),
                        m.relation,
                        m.hamming.unwrap_or_default(),
                        m.near_score.unwrap_or_default(),
                        other.display()
                    ),
                    (Some(other), Some(jaccard), Some(containment)) => println!(
                        "  {}\t{:?}\tjaccard {:.3}\tcontainment {:.3}\tvs {}",
                        m.path.display(),
                        m.relation,
                        jaccard,
                        containment,
                        other.display()
                    ),
                    _ => println!("  {}\t{:?}", m.path.display(), m.relation),
                }
            }
            if let Some(top) = f.pick.ranked.first() {
                println!("  pick\t{}", top.path.display());
                for r in &top.reasons {
                    println!("    - {}: {}", r.name, r.detail);
                }
            }
        }
        if out.families.is_empty() {
            println!("no families (all files unique)");
        }
    }
    Ok(())
}
