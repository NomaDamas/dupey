use std::path::PathBuf;

use rayon::prelude::*;

use crate::near::{
    near_sig, overlap_at_least, score, shared_upper_bound, shingles, NearSignature,
    DEFAULT_CONTAINS_MIN_JACCARD, DEFAULT_CONTAINS_THRESHOLD, DEFAULT_NEAR_THRESHOLD,
    MINHASH_CANDIDATE_THRESHOLD,
};
use crate::store::Shingles;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Relation {
    Exact,
    Near,
    Contains,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FamilyLabel {
    Exact,
    Near,
    Contains,
    Mixed,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FamilyEdge {
    pub relation: Relation,
    pub a: PathBuf,
    pub b: PathBuf,
    pub near_score: f64,
    pub jaccard: Option<f64>,
    pub containment: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hamming: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FamilyMember {
    pub path: PathBuf,
    pub exact_hash: String,
    pub relation: Relation,
    pub joined_with: Option<PathBuf>,
    pub near_score: Option<f64>,
    pub jaccard: Option<f64>,
    pub containment: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hamming: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Family {
    pub id: u32,
    pub members: Vec<FamilyMember>,
    pub edges: Vec<FamilyEdge>,
}

impl Family {
    pub fn label(&self) -> FamilyLabel {
        let mut relations = self.members.iter().map(|m| m.relation);
        let first = match relations.next() {
            Some(r) => r,
            None => return FamilyLabel::Mixed,
        };
        if relations.any(|r| r != first) {
            return FamilyLabel::Mixed;
        }
        match first {
            Relation::Exact => FamilyLabel::Exact,
            Relation::Near => FamilyLabel::Near,
            Relation::Contains => FamilyLabel::Contains,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClusterConfig {
    pub near_threshold: f64,
    pub contains_threshold: f64,
    pub contains_min_jaccard: f64,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            near_threshold: DEFAULT_NEAR_THRESHOLD,
            contains_threshold: DEFAULT_CONTAINS_THRESHOLD,
            contains_min_jaccard: DEFAULT_CONTAINS_MIN_JACCARD,
        }
    }
}

impl ClusterConfig {
    pub fn new(near_threshold: f64, contains_threshold: f64) -> Self {
        Self {
            near_threshold,
            contains_threshold,
            ..Self::default()
        }
    }
}

pub const SKETCH_K: usize = 64;

#[derive(Debug, Clone)]
pub struct ScannedDoc {
    pub path: PathBuf,
    pub exact_hash: String,
    pub byte_hash: Option<String>,
    pub sig: NearSignature,
    pub shingles: Shingles,
}

impl ScannedDoc {
    pub fn from_text(path: PathBuf, text: &str) -> Self {
        let shingles = shingles(text);
        Self::from_precomputed(path, crate::exact_hash_hex(text), near_sig(text), shingles)
    }

    pub fn from_precomputed(
        path: PathBuf,
        exact_hash: String,
        sig: NearSignature,
        shingles: impl Into<Shingles>,
    ) -> Self {
        Self {
            path,
            exact_hash,
            byte_hash: None,
            sig,
            shingles: shingles.into(),
        }
    }

    pub fn from_precomputed_with_byte_hash(
        path: PathBuf,
        exact_hash: String,
        byte_hash: String,
        sig: NearSignature,
        shingles: impl Into<Shingles>,
    ) -> Self {
        let mut doc = Self::from_precomputed(path, exact_hash, sig, shingles);
        doc.byte_hash = Some(byte_hash);
        doc
    }

    pub fn sketch(&self) -> &[u64] {
        let prefix = self.shingles.prefix();
        &prefix[..prefix.len().min(SKETCH_K)]
    }

    fn comparable(&self) -> bool {
        !self.shingles.is_empty()
    }
}

pub fn cluster(docs: &[ScannedDoc], threshold: f64) -> Vec<Family> {
    cluster_with_config(
        docs,
        &ClusterConfig {
            near_threshold: threshold,
            ..ClusterConfig::default()
        },
    )
}

pub fn cluster_with_config(docs: &[ScannedDoc], config: &ClusterConfig) -> Vec<Family> {
    let threshold = config.near_threshold;
    let candidate_threshold = MINHASH_CANDIDATE_THRESHOLD.min(threshold);
    let comp: Vec<usize> = (0..docs.len()).filter(|&i| docs[i].comparable()).collect();
    let mut uf = UnionFind::new(docs.len());

    let mut by_hash: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    for &i in &comp {
        by_hash.entry(&docs[i].exact_hash).or_default().push(i);
    }
    for group in by_hash.values() {
        for &i in &group[1..] {
            uf.union(group[0], i);
        }
    }
    let mut by_byte_hash: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, doc) in docs.iter().enumerate() {
        if !doc.comparable() {
            if let Some(hash) = doc.byte_hash.as_deref() {
                by_byte_hash.entry(hash).or_default().push(i);
            }
        }
    }
    for group in by_byte_hash.values() {
        for &i in &group[1..] {
            uf.union(group[0], i);
        }
    }

    let candidates = CandidateIndex::build(docs, &comp, candidate_threshold);

    let mut edges: Vec<VerifiedEdge> = Vec::new();
    for &i in &comp {
        if let Some(group) = by_hash.get(docs[i].exact_hash.as_str()) {
            if group[0] != i {
                edges.push(VerifiedEdge::exact(group[0], i));
            }
        }
    }
    for group in by_byte_hash.values() {
        for &i in &group[1..] {
            edges.push(VerifiedEdge::exact(group[0], i));
        }
    }

    const VERIFY_CHUNK: usize = 512;
    const PARALLEL_MIN_WORK: usize = 1 << 20;
    let mut pairs = candidates.pairs(docs, &comp);
    let mut chunk: Vec<(usize, usize)> = Vec::with_capacity(VERIFY_CHUNK);
    loop {
        chunk.clear();
        chunk.extend(pairs.by_ref().take(VERIFY_CHUNK));
        if chunk.is_empty() {
            break;
        }
        let pending: Vec<(usize, usize)> = chunk
            .iter()
            .copied()
            .filter(|&(i, j)| uf.find(i) != uf.find(j))
            .collect();
        let work: usize = pending
            .iter()
            .map(|&(i, j)| docs[i].shingles.len() + docs[j].shingles.len())
            .sum();
        let verify = |&(i, j): &(usize, usize)| verify_pair(docs, i, j, config);
        let verified: Vec<Option<VerifiedEdge>> = if work >= PARALLEL_MIN_WORK {
            pending.par_iter().map(verify).collect()
        } else {
            pending.iter().map(verify).collect()
        };
        for edge in verified.into_iter().flatten() {
            uf.union(edge.a, edge.b);
            edges.push(edge);
        }
    }
    drop(pairs);
    drop(candidates);

    let mut components: std::collections::HashMap<usize, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, doc) in docs.iter().enumerate() {
        if doc.comparable() || doc.byte_hash.is_some() {
            components.entry(uf.find(i)).or_default().push(i);
        }
    }
    let mut groups: Vec<Vec<usize>> = components.into_values().filter(|g| g.len() >= 2).collect();
    groups.sort_by_key(|g| g[0]);

    let mut family_of: Vec<Option<usize>> = vec![None; docs.len()];
    for (id, group) in groups.iter().enumerate() {
        for &i in group {
            family_of[i] = Some(id);
        }
    }
    let mut edges_by_family: Vec<Vec<VerifiedEdge>> = vec![Vec::new(); groups.len()];
    for edge in &edges {
        if let Some(id) = family_of[edge.a].or(family_of[edge.b]) {
            edges_by_family[id].push(*edge);
        }
    }

    let mut families: Vec<Family> = groups
        .into_iter()
        .zip(edges_by_family)
        .enumerate()
        .map(|(id, (group, mut family_edges))| {
            family_edges.sort_by(|x, y| {
                edge_rank(y)
                    .partial_cmp(&edge_rank(x))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| (x.a, x.b).cmp(&(y.a, y.b)))
            });
            let members = group
                .iter()
                .map(|&i| member_from_edges(docs, i, &family_edges))
                .collect();
            Family {
                id: id as u32,
                members,
                edges: family_edges.iter().map(|e| e.materialize(docs)).collect(),
            }
        })
        .collect();
    families.sort_by_key(|f| f.id);
    families
}

const LSH_BANDS: usize = 16;
const LSH_BAND_WIDTH: usize = 8;

const MAX_SKETCH_DF: usize = 64;

struct CandidateIndex {
    lsh: gaoya::minhash::MinHashIndex<u64, u32, gaoya::minhash::VecContainer<u32>>,
    postings: Vec<(u64, u32)>,
}

impl CandidateIndex {
    fn build(docs: &[ScannedDoc], comp: &[usize], candidate_threshold: f64) -> Self {
        let mut lsh =
            gaoya::minhash::MinHashIndex::new_index(LSH_BANDS, LSH_BAND_WIDTH, candidate_threshold);
        for &i in comp {
            lsh.insert(doc_id(i), docs[i].sig.values.clone());
        }

        let mut postings: Vec<(u64, u32)> = comp
            .iter()
            .flat_map(|&i| docs[i].sketch().iter().map(move |&h| (h, doc_id(i))))
            .collect();
        postings.sort_unstable();
        let mut kept = 0;
        let mut start = 0;
        while start < postings.len() {
            let value = postings[start].0;
            let end = start + postings[start..].partition_point(|&(h, _)| h == value);
            if end - start <= MAX_SKETCH_DF {
                postings.copy_within(start..end, kept);
                kept += end - start;
            }
            start = end;
        }
        postings.truncate(kept);
        postings.shrink_to_fit();
        Self { lsh, postings }
    }

    fn pairs<'a>(
        &'a self,
        docs: &'a [ScannedDoc],
        comp: &'a [usize],
    ) -> impl Iterator<Item = (usize, usize)> + 'a {
        comp.iter()
            .flat_map(move |&i| self.partners(docs, i).into_iter().map(move |j| (i, j)))
    }

    fn partners(&self, docs: &[ScannedDoc], i: usize) -> Vec<usize> {
        let mut partners: Vec<usize> = self
            .lsh
            .query(&docs[i].sig.values)
            .into_iter()
            .map(|&j| j as usize)
            .filter(|&j| j > i)
            .collect();
        for &h in docs[i].sketch() {
            let start = self.postings.partition_point(|&(value, _)| value < h);
            for &(value, j) in &self.postings[start..] {
                if value != h {
                    break;
                }
                let j = j as usize;
                if j > i && docs[i].exact_hash != docs[j].exact_hash {
                    partners.push(j);
                }
            }
        }
        partners.sort_unstable();
        partners.dedup();
        partners
    }
}

fn doc_id(i: usize) -> u32 {
    u32::try_from(i).expect("dupey indexes at most u32::MAX documents")
}

fn verify_pair(
    docs: &[ScannedDoc],
    i: usize,
    j: usize,
    config: &ClusterConfig,
) -> Option<VerifiedEdge> {
    if docs[i].exact_hash == docs[j].exact_hash {
        return None;
    }
    let (sa, sb) = (&docs[i].shingles, &docs[j].shingles);
    let total = (sa.len() + sb.len()) as f64;
    let jaccard_floor = |t: f64| t * total / (1.0 + t);
    let near_floor = jaccard_floor(config.near_threshold);
    let contains_floor = (config.contains_threshold * sa.len().min(sb.len()) as f64)
        .max(jaccard_floor(config.contains_min_jaccard));
    let min_shared = near_floor.min(contains_floor).ceil().max(0.0) as usize;
    if shared_upper_bound(sa.prefix(), sa.len(), sb.prefix(), sb.len()) < min_shared {
        return None;
    }
    let (a, b) = (load_full(sa), load_full(sb));
    let stats = overlap_at_least(&a, &b, min_shared)?;
    let near_score = score(&docs[i].sig, &docs[j].sig);
    if stats.jaccard >= config.near_threshold {
        return Some(VerifiedEdge {
            relation: Relation::Near,
            a: i,
            b: j,
            near_score,
            jaccard: stats.jaccard,
            containment: stats.max_containment(),
        });
    }
    if stats.max_containment() >= config.contains_threshold
        && stats.jaccard >= config.contains_min_jaccard
    {
        let (container, contained) = if stats.b_in_a >= stats.a_in_b {
            (i, j)
        } else {
            (j, i)
        };
        return Some(VerifiedEdge {
            relation: Relation::Contains,
            a: container,
            b: contained,
            near_score,
            jaccard: stats.jaccard,
            containment: stats.max_containment(),
        });
    }
    None
}

fn load_full(shingles: &Shingles) -> std::borrow::Cow<'_, [u64]> {
    shingles
        .load()
        .unwrap_or_else(|e| panic!("reading shingles back from the shingle store: {e}"))
}

#[derive(Debug, Clone, Copy)]
struct VerifiedEdge {
    relation: Relation,
    a: usize,
    b: usize,
    near_score: f64,
    jaccard: f64,
    containment: f64,
}

impl VerifiedEdge {
    fn exact(i: usize, j: usize) -> Self {
        Self {
            relation: Relation::Exact,
            a: i,
            b: j,
            near_score: 1.0,
            jaccard: 1.0,
            containment: 1.0,
        }
    }

    fn touches(&self, i: usize) -> bool {
        self.a == i || self.b == i
    }

    fn other(&self, i: usize) -> usize {
        if self.a == i {
            self.b
        } else {
            self.a
        }
    }

    fn materialize(&self, docs: &[ScannedDoc]) -> FamilyEdge {
        FamilyEdge {
            relation: self.relation,
            a: docs[self.a].path.clone(),
            b: docs[self.b].path.clone(),
            near_score: self.near_score,
            jaccard: Some(self.jaccard),
            containment: Some(self.containment),
            hamming: None,
        }
    }
}

fn edge_rank(edge: &VerifiedEdge) -> f64 {
    let base = match edge.relation {
        Relation::Exact => 2.0,
        Relation::Near => 1.0,
        Relation::Contains => 0.0,
    };
    base + edge.jaccard.max(edge.containment)
}

fn member_from_edges(docs: &[ScannedDoc], i: usize, edges: &[VerifiedEdge]) -> FamilyMember {
    match edges.iter().find(|e| e.touches(i)) {
        Some(edge) => FamilyMember {
            path: docs[i].path.clone(),
            exact_hash: docs[i].exact_hash.clone(),
            relation: edge.relation,
            joined_with: Some(docs[edge.other(i)].path.clone()),
            near_score: Some(edge.near_score),
            jaccard: Some(edge.jaccard),
            containment: Some(edge.containment),
            hamming: None,
        },
        None => FamilyMember {
            path: docs[i].path.clone(),
            exact_hash: docs[i].exact_hash.clone(),
            relation: Relation::Near,
            joined_with: None,
            near_score: None,
            jaccard: None,
            containment: None,
            hamming: None,
        },
    }
}

pub(crate) struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    pub(crate) fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    pub(crate) fn find(&mut self, x: usize) -> usize {
        if self.parent[x] != x {
            self.parent[x] = self.find(self.parent[x]);
        }
        self.parent[x]
    }

    pub(crate) fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.parent[rb.max(ra)] = ra.min(rb);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::near::{
        containment, exact_jaccard, score, DEFAULT_NEAR_THRESHOLD, MINHASH_CANDIDATE_THRESHOLD,
    };
    use std::path::Path;

    fn doc(name: &str, text: &str) -> ScannedDoc {
        ScannedDoc::from_text(PathBuf::from(name), text)
    }

    fn full(d: &ScannedDoc) -> Vec<u64> {
        d.shingles.load().unwrap().into_owned()
    }

    fn cluster(docs: &[ScannedDoc], config: &ClusterConfig) -> Vec<Family> {
        cluster_with_config(docs, config)
    }

    fn proposal() -> String {
        "프로젝트 제안서\n\n1. 배경\n본 제안은 2026년 하반기 사무 자동화 도입을 위한 것이다. \
         현재 팀은 문서가 폴더에 흩어져 있고 최신본을 찾기 어렵다.\n\n2. 범위\n문서 수집, \
         중복 정리, 검색, 권한은 1단계 범위에 포함하지 않는다.\n\n3. 일정\n킥오프는 9월 1일, \
         파일럿은 10월 말까지 진행한다.\n\n4. 예산\n예상 비용은 3,200만 원이다.\n"
            .to_string()
    }

    fn paragraphs(prefix: &str, n: usize) -> String {
        (1..=n)
            .map(|i| format!("{prefix} 문단 {i}: 이 문서의 {i}번째 고유 내용입니다."))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn noise(seed: u64, lines: usize) -> String {
        const SYLLABLES: &[char] = &[
            '가', '나', '다', '라', '마', '바', '사', '아', '자', '차', '카', '타', '파', '하',
            '거', '너', '더', '러', '머', '버', '서', '어', '저', '처', '커', '터', '퍼', '허',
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

    fn template_siblings(n: usize, shared_lines: usize, body_lines: usize) -> Vec<ScannedDoc> {
        let boilerplate = noise(1, shared_lines);
        (0..n)
            .map(|i| {
                doc(
                    &format!("양식_{i}.docx"),
                    &format!("{boilerplate}{}", noise(100 + i as u64, body_lines)),
                )
            })
            .collect()
    }

    #[test]
    fn contains_threshold_is_separate_from_near_threshold() {
        let docs = template_siblings(2, 93, 7);
        let observed = containment(&full(&docs[0]), &full(&docs[1]))
            .max(containment(&full(&docs[1]), &full(&docs[0])));
        assert!(
            (DEFAULT_NEAR_THRESHOLD..DEFAULT_CONTAINS_THRESHOLD).contains(&observed),
            "fixture must land between the two thresholds, got {observed}"
        );

        assert!(
            cluster(&docs, &ClusterConfig::default()).is_empty(),
            "shared-template siblings must not pass the stricter contains gate"
        );

        let permissive = ClusterConfig {
            contains_threshold: DEFAULT_NEAR_THRESHOLD,
            ..ClusterConfig::default()
        };
        assert_eq!(
            cluster(&docs, &permissive).len(),
            1,
            "the same pair merges once contains uses the near threshold"
        );
    }

    #[test]
    fn template_siblings_do_not_form_one_family() {
        let docs = template_siblings(8, 93, 7);
        let families = cluster(&docs, &ClusterConfig::default());
        assert!(
            families.is_empty(),
            "expected no family, got {:?}",
            families.iter().map(|f| f.members.len()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn plain_addition_still_joins_by_contains() {
        let draft = noise(7, 40);
        let final_doc = format!("{draft}{}", noise(8, 40));
        let docs = vec![doc("초안.docx", &draft), doc("최종.docx", &final_doc)];
        let families = cluster(&docs, &ClusterConfig::default());
        assert_eq!(families.len(), 1);
        assert!(families[0]
            .members
            .iter()
            .any(|m| m.relation == Relation::Contains));
    }

    #[test]
    fn family_records_the_edge_that_joined_each_pair() {
        let draft = noise(7, 40);
        let final_doc = format!("{draft}{}", noise(8, 40));
        let docs = vec![doc("초안.docx", &draft), doc("최종.docx", &final_doc)];
        let families = cluster(&docs, &ClusterConfig::default());

        let edges = &families[0].edges;
        assert_eq!(edges.len(), 1, "one verified pair means one edge");
        let edge = &edges[0];
        assert_eq!(edge.relation, Relation::Contains);
        assert_eq!(edge.a, PathBuf::from("최종.docx"), "a is the container");
        assert_eq!(edge.b, PathBuf::from("초안.docx"), "b is the contained");
        assert!(edge.containment.unwrap() >= DEFAULT_CONTAINS_THRESHOLD);
        assert!(edge.jaccard.unwrap() < DEFAULT_NEAR_THRESHOLD);
    }

    #[test]
    fn member_reports_its_real_evidence_not_a_near_fallback() {
        let draft = noise(7, 40);
        let final_doc = format!("{draft}{}", noise(8, 40));
        let edited = draft.replacen('가', "나", 3);
        let docs = vec![
            doc("최종.docx", &final_doc),
            doc("초안.docx", &draft),
            doc("초안_수정.docx", &edited),
        ];
        let families = cluster(&docs, &ClusterConfig::default());
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].members.len(), 3);

        for member in &families[0].members {
            let joined = member
                .joined_with
                .as_ref()
                .expect("every member of a family has evidence");
            assert_ne!(joined, &member.path);
            if member.relation == Relation::Near {
                assert!(
                    member.jaccard.unwrap() >= DEFAULT_NEAR_THRESHOLD,
                    "{} claims near at jaccard {:?}",
                    member.path.display(),
                    member.jaccard
                );
            }
        }

        let container = families[0]
            .members
            .iter()
            .find(|m| m.path == Path::new("최종.docx"))
            .unwrap();
        assert_eq!(container.relation, Relation::Contains);
        assert!(container
            .joined_with
            .as_deref()
            .is_some_and(|p| p.to_string_lossy().starts_with("초안")));
        assert!(container.containment.unwrap() >= DEFAULT_CONTAINS_THRESHOLD);
    }

    #[test]
    fn family_label_is_mixed_when_members_join_differently() {
        let draft = noise(7, 40);
        let final_doc = format!("{draft}{}", noise(8, 40));
        let edited = draft.replacen('가', "나", 3);
        let docs = vec![
            doc("최종.docx", &final_doc),
            doc("초안.docx", &draft),
            doc("초안_수정.docx", &edited),
        ];
        let families = cluster(&docs, &ClusterConfig::default());
        assert_eq!(families[0].label(), FamilyLabel::Mixed);
    }

    #[test]
    fn exact_copies_are_recorded_as_exact_edges() {
        let t = proposal();
        let docs = vec![doc("a.docx", &t), doc("b 복사본.docx", &t)];
        let families = cluster(&docs, &ClusterConfig::default());
        assert_eq!(families[0].label(), FamilyLabel::Exact);
        assert_eq!(families[0].edges.len(), 1);
        assert_eq!(families[0].edges[0].relation, Relation::Exact);
        assert_eq!(families[0].edges[0].jaccard, Some(1.0));
    }

    #[test]
    fn clustering_is_deterministic_under_parallel_verification() {
        let mut docs = template_siblings(6, 60, 40);
        docs.extend([
            doc("초안.docx", &noise(7, 40)),
            doc("최종.docx", &format!("{}{}", noise(7, 40), noise(8, 40))),
        ]);
        let first = cluster(&docs, &ClusterConfig::default());
        for _ in 0..8 {
            let again = cluster(&docs, &ClusterConfig::default());
            assert_eq!(first.len(), again.len());
            for (a, b) in first.iter().zip(&again) {
                assert_eq!(a.id, b.id);
                let pa: Vec<_> = a.members.iter().map(|m| &m.path).collect();
                let pb: Vec<_> = b.members.iter().map(|m| &m.path).collect();
                assert_eq!(pa, pb);
                assert_eq!(a.edges.len(), b.edges.len());
                assert_eq!(a.label(), b.label());
            }
        }
    }

    #[test]
    fn exact_group() {
        let t = proposal();
        let docs = vec![doc("a.docx", &t), doc("b 복사본.docx", &t)];
        let fams = cluster(&docs, &ClusterConfig::default());
        assert_eq!(fams.len(), 1);
        assert_eq!(fams[0].members.len(), 2);
        assert!(fams[0]
            .members
            .iter()
            .all(|m| m.relation == Relation::Exact));
    }

    #[test]
    fn legacy_cluster_threshold_api_still_works() {
        let t = proposal();
        let docs = vec![doc("a.docx", &t), doc("b 복사본.docx", &t)];
        let fams = super::cluster(&docs, DEFAULT_NEAR_THRESHOLD);
        assert_eq!(fams.len(), 1);
        assert_eq!(fams[0].label(), FamilyLabel::Exact);
    }

    #[test]
    fn near_family_above_threshold() {
        let a = proposal();
        let b = a.replace("3,200만 원", "3,500만 원");
        let docs = vec![doc("제안서.docx", &a), doc("제안서_최종.docx", &b)];
        let fams = cluster(&docs, &ClusterConfig::default());
        assert_eq!(fams.len(), 1);
        let near = fams[0]
            .members
            .iter()
            .find(|m| m.relation == Relation::Near)
            .expect("one member should join by near");
        assert!(near.near_score.unwrap() >= 0.85);
    }

    #[test]
    fn minhash_candidate_below_final_threshold_uses_exact_jaccard() {
        let base = (0..240)
            .map(|i| format!("문서고유문장{i:04}"))
            .collect::<Vec<_>>();
        let base_text = base.join(" ");
        let base_doc = doc("draft.hwp", &base_text);
        let variant_text = (1..80)
            .find_map(|changed| {
                let mut variant = base.clone();
                for (i, word) in variant.iter_mut().take(changed).enumerate() {
                    *word = format!("수정문장{i:04}");
                }
                let text = variant.join(" ");
                let candidate = doc("candidate.hwp", &text);
                let estimate = score(&base_doc.sig, &candidate.sig);
                let jaccard = exact_jaccard(&full(&base_doc), &full(&candidate));
                ((MINHASH_CANDIDATE_THRESHOLD..DEFAULT_NEAR_THRESHOLD).contains(&estimate)
                    && jaccard >= DEFAULT_NEAR_THRESHOLD)
                    .then_some(text)
            })
            .expect("fixture should expose a MinHash false negative near the threshold");

        let docs = vec![base_doc, doc("final.hwp", &variant_text)];
        let families = cluster(&docs, &ClusterConfig::default());
        assert_eq!(families.len(), 1);
        let near = families[0]
            .members
            .iter()
            .find(|member| member.path == Path::new("final.hwp"))
            .unwrap();
        assert_eq!(near.relation, Relation::Near);
        assert!(near.near_score.unwrap() < DEFAULT_NEAR_THRESHOLD);
        assert!(near.jaccard.unwrap() >= DEFAULT_NEAR_THRESHOLD);
    }

    #[test]
    fn minhash_candidate_above_final_threshold_needs_exact_jaccard() {
        let base_text = paragraphs("기준", 30);
        let extended_text = format!("{base_text}\n{}", paragraphs("부록추가내용", 40));
        let base_doc = doc("base.hwp", &base_text);
        let mut candidate = doc("different.hwp", &extended_text);
        assert!(exact_jaccard(&full(&base_doc), &full(&candidate)) < DEFAULT_NEAR_THRESHOLD);
        assert!(containment(&full(&candidate), &full(&base_doc)) >= DEFAULT_NEAR_THRESHOLD);
        candidate.sig = base_doc.sig.clone();
        let docs = vec![base_doc, candidate];
        let families = cluster(&docs, &ClusterConfig::default());
        assert_eq!(families.len(), 1);
        let member = families[0]
            .members
            .iter()
            .find(|member| member.path == Path::new("different.hwp"))
            .unwrap();
        assert_eq!(member.relation, Relation::Contains);
        assert!(member.near_score.unwrap() >= DEFAULT_NEAR_THRESHOLD);
        assert!(member.jaccard.unwrap() < DEFAULT_NEAR_THRESHOLD);
    }

    #[test]
    fn contains_family() {
        let draft = paragraphs("초안", 10);
        let appendix = [
            "부록 A: 분기별 매출 측정 결과와 원자재 단가 표를 수록한다.",
            "부록 B: 현장 설문 응답 원문과 면담 메모를 옮긴다.",
            "부록 C: 참고 문헌 목록과 인용 출처를 덧붙인다.",
            "부록 D: 운영 체크리스트와 검수 서명란을 첨부한다.",
            "부록 E: 시설 도면 축척과 배선 경로 요약을 싣는다.",
        ]
        .join("\n");
        let final_doc = format!("{draft}\n{appendix}");
        let docs = vec![
            doc("보고서_초안.docx", &draft),
            doc("보고서_최종.docx", &final_doc),
        ];
        let fams = cluster(&docs, &ClusterConfig::default());
        assert_eq!(fams.len(), 1, "draft inside final must still be family");
        let contains = fams[0]
            .members
            .iter()
            .find(|m| m.relation == Relation::Contains)
            .expect("one member should join by contains");
        assert!(contains.containment.unwrap() >= 0.9);
        assert!(contains.near_score.unwrap() < DEFAULT_NEAR_THRESHOLD);
    }

    #[test]
    fn unrelated_docs_form_no_family() {
        let docs = vec![
            doc("a.txt", &proposal()),
            doc(
                "b.txt",
                "오늘 점심은 김치찌개다. 오후에는 운동을 하고 책을 읽는다.",
            ),
        ];
        assert!(cluster(&docs, &ClusterConfig::default()).is_empty());
    }

    #[test]
    fn byte_identical_empty_text_clusters_as_exact() {
        let empty = near_sig("");
        let shingles = shingles("");
        let docs = vec![
            ScannedDoc::from_precomputed_with_byte_hash(
                PathBuf::from("scan1.pdf"),
                crate::exact_hash_hex(""),
                crate::byte_hash_hex(b"pdf"),
                empty.clone(),
                shingles.clone(),
            ),
            ScannedDoc::from_precomputed_with_byte_hash(
                PathBuf::from("scan2.pdf"),
                crate::exact_hash_hex(""),
                crate::byte_hash_hex(b"pdf"),
                empty,
                shingles,
            ),
        ];
        let fams = cluster(&docs, &ClusterConfig::default());
        assert_eq!(fams.len(), 1);
        assert!(fams[0]
            .members
            .iter()
            .all(|member| member.relation == Relation::Exact));
    }

    #[test]
    fn byte_different_empty_text_does_not_cluster() {
        let docs = vec![
            ScannedDoc::from_precomputed_with_byte_hash(
                PathBuf::from("scan1.pdf"),
                crate::exact_hash_hex(""),
                crate::byte_hash_hex(b"pdf-a"),
                near_sig(""),
                shingles(""),
            ),
            ScannedDoc::from_precomputed_with_byte_hash(
                PathBuf::from("scan2.pdf"),
                crate::exact_hash_hex(""),
                crate::byte_hash_hex(b"pdf-b"),
                near_sig(""),
                shingles(""),
            ),
        ];
        assert!(cluster(&docs, &ClusterConfig::default()).is_empty());
    }

    #[test]
    fn transitive_near_merges() {
        let a = paragraphs("버전", 40);
        let b = a.replace("1번째", "첫번째");
        let c = b.replace("10번째", "열th");
        let docs = vec![doc("v1.docx", &a), doc("v2.docx", &b), doc("v3.docx", &c)];
        let fams = cluster(&docs, &ClusterConfig::default());
        assert_eq!(fams.len(), 1);
        assert_eq!(fams[0].members.len(), 3);
    }

    #[test]
    fn a_shared_fragment_does_not_chain_unrelated_documents() {
        let fragment = noise(50, 4);
        let docs = vec![
            doc("조각.txt", &fragment),
            doc(
                "보고서_A.pdf",
                &format!("{}{fragment}{}", noise(11, 60), noise(12, 60)),
            ),
            doc(
                "보고서_B.pdf",
                &format!("{}{fragment}{}", noise(21, 60), noise(22, 60)),
            ),
        ];
        let overlap = crate::near::overlap(&full(&docs[0]), &full(&docs[1]));
        assert!(
            overlap.max_containment() >= DEFAULT_CONTAINS_THRESHOLD,
            "fixture must be genuinely contained, got {}",
            overlap.max_containment()
        );
        assert!(
            overlap.jaccard < DEFAULT_CONTAINS_MIN_JACCARD,
            "fixture must be fragment-scale, got {}",
            overlap.jaccard
        );

        assert!(
            cluster(&docs, &ClusterConfig::default()).is_empty(),
            "a fragment must not bridge unrelated documents"
        );
    }

    #[test]
    fn contains_found_even_when_lsh_misses() {
        let draft = paragraphs("초안", 10);
        let mut final_doc = draft.clone();
        for pool in 0..30 {
            final_doc.push('\n');
            final_doc.push_str(&paragraphs(&format!("부록{pool}"), 8));
        }
        let docs = vec![doc("초안.docx", &draft), doc("최종.docx", &final_doc)];
        let fams = cluster(&docs, &ClusterConfig::default());
        assert_eq!(fams.len(), 1, "draft in big final must cluster via sketch");
        assert!(fams[0]
            .members
            .iter()
            .any(|m| m.relation == Relation::Contains));
    }

    #[test]
    fn sketch_size_bounded() {
        let big = paragraphs("대형", 2000);
        let d = doc("big.txt", &big);
        assert_eq!(d.sketch().len(), SKETCH_K);
    }

    #[test]
    fn sketch_is_prefix_of_sorted_shingles() {
        let d = doc("a.txt", &paragraphs("x", 20));
        assert_eq!(d.sketch(), &full(&d)[..d.sketch().len()]);
    }

    #[test]
    fn from_precomputed_reuses_scan_fingerprint() {
        let text = proposal();
        let exact_hash = crate::exact_hash_hex(&text);
        let sig = near_sig(&text);
        let shingles = shingles(&text);
        let expected_sig = sig.clone();
        let expected_shingles = shingles.clone();

        let d = ScannedDoc::from_precomputed(
            PathBuf::from("prepared.txt"),
            exact_hash.clone(),
            sig,
            shingles,
        );

        assert_eq!(d.path, PathBuf::from("prepared.txt"));
        assert_eq!(d.exact_hash, exact_hash);
        assert_eq!(d.sig, expected_sig);
        assert_eq!(
            d.sketch(),
            &expected_shingles[..expected_shingles.len().min(SKETCH_K)]
        );
        assert_eq!(full(&d), expected_shingles);
    }

    #[test]
    fn multiple_families() {
        let p = proposal();
        let p2 = p.replace("3,200만 원", "3,500만 원");
        let r = paragraphs("보고", 10);
        let docs = vec![
            doc("제안서.docx", &p),
            doc("제안서_최종.docx", &p2),
            doc("보고서.docx", &r),
            doc("보고서 사본.docx", &r),
            doc("메모.txt", "내일 회의실 예약하기"),
        ];
        let fams = cluster(&docs, &ClusterConfig::default());
        assert_eq!(fams.len(), 2);
        let mut sizes: Vec<usize> = fams.iter().map(|f| f.members.len()).collect();
        sizes.sort();
        assert_eq!(sizes, vec![2, 2]);
        assert_ne!(fams[0].id, fams[1].id);
    }

    fn reference_candidates(docs: &[ScannedDoc], threshold: f64) -> Vec<(usize, usize)> {
        let comp: Vec<usize> = (0..docs.len()).filter(|&i| docs[i].comparable()).collect();
        let mut lsh = gaoya::minhash::MinHashIndex::new(LSH_BANDS, LSH_BAND_WIDTH, threshold);
        for &i in &comp {
            lsh.insert(i, docs[i].sig.values.clone());
        }
        let mut df: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
        for &i in &comp {
            for &h in docs[i].sketch() {
                *df.entry(h).or_default() += 1;
            }
        }
        let mut pairs = std::collections::BTreeSet::new();
        for &i in &comp {
            for &j in lsh.query(&docs[i].sig.values) {
                if j != i {
                    pairs.insert((i.min(j), i.max(j)));
                }
            }
        }
        for (n, &i) in comp.iter().enumerate() {
            for &j in &comp[n + 1..] {
                let shares_rare_value = docs[i]
                    .sketch()
                    .iter()
                    .any(|h| df[h] <= MAX_SKETCH_DF && docs[j].sketch().contains(h));
                if shares_rare_value && docs[i].exact_hash != docs[j].exact_hash {
                    pairs.insert((i, j));
                }
            }
        }
        pairs.into_iter().collect()
    }

    fn mixed_corpus() -> Vec<ScannedDoc> {
        let mut docs = template_siblings(70, 30, 6);
        let other_boilerplate = noise(2, 30);
        docs.extend((0..12).map(|i| {
            doc(
                &format!("서식_{i}.docx"),
                &format!("{other_boilerplate}{}", noise(500 + i, 6)),
            )
        }));
        let p = proposal();
        docs.extend([
            doc("제안서.docx", &p),
            doc("제안서_수정.docx", &p.replace("3,200만 원", "3,500만 원")),
            doc("제안서 사본.docx", &p),
            doc("초안.docx", &noise(7, 20)),
            doc("최종.docx", &format!("{}{}", noise(7, 20), noise(8, 4))),
            doc("빈 문서.txt", ""),
        ]);
        docs
    }

    #[test]
    fn streamed_candidates_match_their_definition() {
        let docs = mixed_corpus();
        let comp: Vec<usize> = (0..docs.len()).filter(|&i| docs[i].comparable()).collect();
        let threshold = MINHASH_CANDIDATE_THRESHOLD;

        let streamed: Vec<(usize, usize)> = CandidateIndex::build(&docs, &comp, threshold)
            .pairs(&docs, &comp)
            .collect();

        let expected = reference_candidates(&docs, threshold);
        assert_eq!(streamed, expected);
        let shared = docs[0]
            .sketch()
            .iter()
            .filter(|h| docs[69].sketch().contains(h));
        assert!(shared.count() > 0, "siblings must share sketch values");
        assert!(
            !expected.contains(&(0, 69)),
            "a value held by 70 documents must not make them candidates"
        );
        assert!(expected.contains(&(70, 71)), "12 siblings stay indexed");
    }

    #[test]
    fn stored_shingles_cluster_exactly_like_resident_ones() {
        let resident = mixed_corpus();
        let store = std::sync::Arc::new(crate::store::ShingleStore::temp().unwrap());
        let stored: Vec<ScannedDoc> = resident
            .iter()
            .map(|d| {
                let mut d = d.clone();
                let values = d.shingles.load().unwrap().into_owned();
                d.shingles = crate::store::Shingles::stored(values, &store).unwrap();
                d
            })
            .collect();
        assert!(store.bytes_written() > 0, "fixture must actually spill");

        let config = ClusterConfig::default();
        let expected = cluster(&resident, &config);
        assert!(expected.len() >= 2, "fixture must form families");
        assert_eq!(
            format!("{:?}", cluster(&stored, &config)),
            format!("{expected:?}")
        );
    }
}
