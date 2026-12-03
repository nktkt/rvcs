use std::collections::{HashMap, HashSet, hash_map::Entry};

use crate::{
    Result,
    object::{ObjectId, ObjectStore},
};

/// Return the common ancestors that have no other common ancestor as a descendant.
pub(super) fn best_bases(
    store: &ObjectStore,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<Vec<ObjectId>> {
    best_bases_for_tips(store, &[ours], theirs)
}

/// Find bases for a virtual merge of the left tips without creating a commit.
pub(super) fn best_bases_for_tips(
    store: &ObjectStore,
    left_tips: &[ObjectId],
    right: ObjectId,
) -> Result<Vec<ObjectId>> {
    let mut parents = HashMap::new();
    let left = ancestors(store, left_tips, &mut parents)?;
    let right = ancestors(store, &[right], &mut parents)?;
    let common = left.intersection(&right);
    let mut best: HashSet<_> = common.clone().copied().collect();

    // Every ancestor of a common commit is common. Removing its direct parents
    // for each common commit therefore removes every dominated candidate.
    for id in common {
        for parent in &parents[id] {
            best.remove(parent);
        }
    }
    let mut best: Vec<_> = best.into_iter().collect();
    best.sort_unstable();
    Ok(best)
}

fn ancestors(
    store: &ObjectStore,
    tips: &[ObjectId],
    parents: &mut HashMap<ObjectId, Vec<ObjectId>>,
) -> Result<HashSet<ObjectId>> {
    let mut seen = HashSet::new();
    let mut pending = tips.to_vec();
    while let Some(id) = pending.pop() {
        if seen.insert(id) {
            let edges = match parents.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(store.read_commit(id)?.parents),
            };
            pending.extend(edges.iter().copied());
        }
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{Commit, Object, Signature, Tree};

    fn commit(store: &ObjectStore, name: &str, parents: &[ObjectId]) -> Result<ObjectId> {
        let tree = store.write(&Object::Tree(Tree::default()))?;
        store.write(&Object::Commit(Commit {
            tree,
            parents: parents.to_vec(),
            author: Signature {
                name: "Test".into(),
                email: "test@example.com".into(),
            },
            timestamp: 0,
            message: name.into(),
        }))
    }

    #[test]
    fn follows_second_parent_and_discards_dominated_ancestors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let old = commit(&store, "root", &[])?;
        let base = commit(&store, "base", &[old])?;
        let other = commit(&store, "other root", &[])?;
        let side = commit(&store, "side", &[base])?;
        let ours = commit(&store, "ours", &[other, side])?;
        let theirs = commit(&store, "theirs", &[old, base])?;
        assert_eq!(best_bases(&store, ours, theirs)?, [base]);
        assert_eq!(best_bases(&store, ours, base)?, [base]);
        assert_eq!(best_bases(&store, base, base)?, [base]);
        assert!(best_bases(&store, other, theirs)?.is_empty());
        Ok(())
    }

    #[test]
    fn criss_cross_returns_both_incomparable_bases_in_id_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let root = commit(&store, "root", &[])?;
        let a = commit(&store, "a", &[root])?;
        let b = commit(&store, "b", &[root])?;
        let ours = commit(&store, "merge b into a", &[a, b])?;
        let theirs = commit(&store, "merge a into b", &[b, a])?;
        let mut expected = [a, b];
        expected.sort_unstable();
        assert_eq!(best_bases(&store, ours, theirs)?, expected);
        assert_eq!(best_bases(&store, theirs, ours)?, expected);
        assert_eq!(best_bases_for_tips(&store, &[a, b], theirs)?, expected);
        assert_eq!(best_bases_for_tips(&store, &[root, b], theirs)?, [b]);
        Ok(())
    }
}
