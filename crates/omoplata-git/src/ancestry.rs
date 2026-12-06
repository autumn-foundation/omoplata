//! Common ancestry in an imported commit graph (ADR-0014).
//!
//! Merging git-side work into omo trunk needs the three-way merge's base: the
//! best common ancestor of what omo already holds (the last bridged commit, plus
//! any git commits merged since) and the git tip being merged. "Best" is git's
//! definition: a common ancestor that is not an ancestor of another common
//! ancestor.
//!
//! The set of common ancestors is closed under "parent of", so a common
//! ancestor is redundant exactly when one of its children is also a common
//! ancestor. That makes the best bases the common ancestors with no child in
//! the set, found in time linear in the set's size.

use std::collections::HashSet;

use crate::import::GitImport;
use crate::object::GitOid;

impl GitImport {
    /// Every commit reachable from any of `heads` through the imported commit
    /// graph, the heads included. A shallow boundary ends a path, as in
    /// [`Self::is_ancestor`]. A head that was not imported is still included,
    /// so a caller can tell "unknown" from "no shared history".
    #[must_use]
    pub fn ancestors_of(&self, heads: &[GitOid]) -> HashSet<GitOid> {
        let mut seen = HashSet::new();
        let mut stack: Vec<GitOid> = heads.to_vec();
        while let Some(oid) = stack.pop() {
            if !seen.insert(oid) {
                continue;
            }
            if let Some(commit) = self.commit_dag.get(&oid) {
                stack.extend(commit.parents.iter().copied());
            }
        }
        seen
    }

    /// The best common ancestors of the commit set `ours` and the commit
    /// `theirs`: every commit reachable from both that is not an ancestor of
    /// another such commit, sorted by oid.
    ///
    /// One element is the ordinary case. None means the histories share
    /// nothing in this import; two or more is a criss-cross history, which
    /// callers refuse rather than guess a base for.
    #[must_use]
    pub fn merge_bases(&self, ours: &[GitOid], theirs: GitOid) -> Vec<GitOid> {
        let left = self.ancestors_of(ours);
        let right = self.ancestors_of(&[theirs]);
        let common: HashSet<GitOid> = left.intersection(&right).copied().collect();
        let mut has_common_child: HashSet<GitOid> = HashSet::new();
        for oid in &common {
            if let Some(commit) = self.commit_dag.get(oid) {
                for parent in &commit.parents {
                    if common.contains(parent) {
                        has_common_child.insert(*parent);
                    }
                }
            }
        }
        let mut best: Vec<GitOid> = common
            .into_iter()
            .filter(|oid| !has_common_child.contains(oid))
            .collect();
        best.sort_by_key(GitOid::hex);
        best
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};
    use std::fmt::Write as _;

    use super::*;
    use crate::object::GitCommit;

    fn oid(n: u8) -> GitOid {
        GitOid::from_bytes([n; 20])
    }

    /// A commit graph from `(commit, parents)` pairs.
    fn graph(edges: &[(u8, &[u8])]) -> GitImport {
        let mut dag = HashMap::new();
        for (commit, parents) in edges {
            let mut body = format!("tree {}\n", oid(0).hex());
            for p in *parents {
                let _ = writeln!(body, "parent {}", oid(*p).hex());
            }
            body.push_str("author A <a@x> 0 +0000\ncommitter A <a@x> 0 +0000\n\nm\n");
            dag.insert(oid(*commit), GitCommit::parse(body.as_bytes()).unwrap());
        }
        GitImport {
            oid_map: HashMap::new(),
            git_objects: HashMap::new(),
            commit_dag: dag,
            refs: Vec::new(),
            blobs: 0,
            trees: 0,
            commits: edges.len(),
            tags: 0,
            shallow: BTreeSet::new(),
        }
    }

    #[test]
    fn diverged_branches_meet_at_the_fork() {
        // 1 - 2 - 3 (ours)
        //      \
        //       4 - 5 (theirs)
        let g = graph(&[(1, &[]), (2, &[1]), (3, &[2]), (4, &[2]), (5, &[4])]);
        assert_eq!(g.merge_bases(&[oid(3)], oid(5)), vec![oid(2)]);
        assert_eq!(g.merge_bases(&[oid(5)], oid(3)), vec![oid(2)]);
    }

    #[test]
    fn an_ancestor_is_its_own_base() {
        let g = graph(&[(1, &[]), (2, &[1]), (3, &[2])]);
        assert_eq!(g.merge_bases(&[oid(3)], oid(2)), vec![oid(2)]);
        assert_eq!(g.merge_bases(&[oid(2)], oid(3)), vec![oid(2)]);
        assert_eq!(g.merge_bases(&[oid(3)], oid(3)), vec![oid(3)]);
    }

    #[test]
    fn extra_heads_move_the_base_forward() {
        // ours = {3, 4}: trunk already merged git commit 4, so merging 5 (a
        // child of 4) uses 4 as its base, not the fork point 2.
        let g = graph(&[(1, &[]), (2, &[1]), (3, &[2]), (4, &[2]), (5, &[4])]);
        assert_eq!(g.merge_bases(&[oid(3), oid(4)], oid(5)), vec![oid(4)]);
    }

    #[test]
    fn a_merge_commit_carries_both_histories() {
        // 6 merges 3 and 4; merging 5 (child of 4) from 6 uses 4.
        let g = graph(&[
            (1, &[]),
            (2, &[1]),
            (3, &[2]),
            (4, &[2]),
            (5, &[4]),
            (6, &[3, 4]),
        ]);
        assert_eq!(g.merge_bases(&[oid(6)], oid(5)), vec![oid(4)]);
    }

    #[test]
    fn criss_cross_has_two_bases() {
        //   1 - 2 ----- 5 (merges 2, 3)
        //    \     \ /
        //     3 --- 4 (merges 3, 2)
        let g = graph(&[(1, &[]), (2, &[1]), (3, &[1]), (4, &[3, 2]), (5, &[2, 3])]);
        assert_eq!(g.merge_bases(&[oid(4)], oid(5)), vec![oid(2), oid(3)]);
    }

    #[test]
    fn unrelated_histories_share_nothing() {
        let g = graph(&[(1, &[]), (2, &[])]);
        assert!(g.merge_bases(&[oid(1)], oid(2)).is_empty());
        // A head the import never saw is its own (lone) ancestor.
        assert!(g.ancestors_of(&[oid(9)]).contains(&oid(9)));
    }
}
