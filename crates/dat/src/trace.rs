//! ADR 0018's trace (docs/parts/review.md "Trace"): acceptance criterion → tests → hunks, from
//! which chunk's commits wrote each hunk of the branch. Commit-based only: coverage of the test
//! run is not used, and a chunk's criteria map to all its tests (the test author's output names
//! no criterion per test).
use crate::tiers::is_test;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// A chunk's commits on the primary repo: those after `start` up to `end` (its head when it
/// finished; unfinished: the next chunk's start, else the branch head).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChunkSpan {
    pub id: String,
    pub acceptance: Vec<String>,
    pub start: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
}

/// One chunk's line of the trace: its criteria, the test hunks and the code hunks its commits wrote.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TraceChunk {
    pub chunk: String,
    pub criteria: Vec<String>,
    pub tests: Vec<String>,
    pub hunks: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    pub chunks: Vec<TraceChunk>,
    /// Hunks no tested chunk wrote: "not explained by any test", so `must-read`.
    pub untraced: Vec<String>,
}

/// `hunks`: (id, file, the commits that wrote it); `spans`: each chunk with its commits.
pub fn build(hunks: &[(String, String, Vec<String>)], spans: &[(ChunkSpan, HashSet<String>)]) -> Trace {
    let mut chunks: Vec<TraceChunk> = spans.iter()
        .map(|(s, _)| TraceChunk { chunk: s.id.clone(), criteria: s.acceptance.clone(), ..Default::default() }).collect();
    let owners: Vec<Vec<usize>> = hunks.iter()
        .map(|(_, _, shas)| (0..spans.len()).filter(|i| shas.iter().any(|sha| spans[*i].1.contains(sha))).collect()).collect();
    for ((id, file, _), of) in hunks.iter().zip(&owners) {
        for i in of {
            if is_test(file) { chunks[*i].tests.push(id.clone()) } else { chunks[*i].hunks.push(id.clone()) }
        }
    }
    let untraced = hunks.iter().zip(&owners).filter(|(_, of)| !of.iter().any(|i| !chunks[*i].tests.is_empty()))
        .map(|((id, _, _), _)| id.clone()).collect();
    Trace { chunks, untraced }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hunks_of_a_chunk_without_tests_or_of_no_chunk_are_untraced() {
        let span = |id: &str, shas: &[&str]| (ChunkSpan { id: id.into(), acceptance: vec![format!("{id} works")], ..Default::default() },
            shas.iter().map(|s| s.to_string()).collect::<HashSet<_>>());
        let h = |id: &str, file: &str, shas: &[&str]| (id.to_string(), file.to_string(), shas.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let t = build(&[h("t/a.test.js:1", "t/a.test.js", &["a1"]), h("a.js:1", "a.js", &["a2"]), h("b.js:1", "b.js", &["b1"]),
            h("c.js:4", "c.js", &["zz"])], &[span("1", &["a1", "a2"]), span("2", &["b1"])]);
        assert_eq!(t.chunks[0], TraceChunk { chunk: "1".into(), criteria: vec!["1 works".into()], tests: vec!["t/a.test.js:1".into()], hunks: vec!["a.js:1".into()] });
        assert!(t.chunks[1].tests.is_empty() && t.chunks[1].hunks == ["b.js:1"]);
        assert_eq!(t.untraced, ["b.js:1", "c.js:4"]);
    }
}
