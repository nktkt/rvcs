use std::collections::{BTreeMap, BTreeSet};

use similar::TextMerge;

use crate::Result;
use crate::object::{Object, ObjectId, ObjectStore, TreeEntry};

use super::merge_state::in_scopes;

type Files = BTreeMap<String, TreeEntry>;

pub(super) struct MergePlan {
    pub(super) files: Files,
    pub(super) conflicts: BTreeSet<String>,
}

pub(super) fn plan_with_base(
    store: &ObjectStore,
    base: &MergePlan,
    ours: &Files,
    theirs: &Files,
    branch: &str,
) -> Result<MergePlan> {
    let paths: BTreeSet<_> = base
        .files
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();
    let mut files = Files::new();
    let mut conflicts = BTreeSet::new();
    for path in paths {
        let left = ours.get(path).copied();
        let right = theirs.get(path).copied();
        // A conflict placeholder from a virtual base is not an ancestor version.
        // Only actual agreement at the two tips settles an ambiguous path.
        let ambiguous = in_scopes(&base.conflicts, path);
        let ancestor = base.files.get(path).copied().filter(|_| !ambiguous);
        let choice = if ambiguous {
            (left == right).then_some(left)
        } else {
            resolve(ancestor, left, right)
        };
        let (file, conflict) = match choice {
            Some(file) => (file, false),
            None => merge_divergent(store, ancestor, left, right, branch)?,
        };
        if let Some(entry) = file {
            files.insert(path.clone(), entry);
        }
        if conflict {
            conflicts.insert(path.clone());
        }
    }

    // A flat merge can select both a file and one of its children. Keep our
    // entire subtree at each outermost collision so the plan can be checked out.
    let roots: BTreeSet<_> = files
        .keys()
        .filter_map(|key| {
            key.match_indices('/')
                .map(|(end, _)| &key[..end])
                .find(|ancestor| files.contains_key(*ancestor))
                .map(str::to_owned)
        })
        .collect();
    if !roots.is_empty() {
        let covered = |key: &str| in_scopes(&roots, key);
        files.retain(|path, _| !covered(path));
        files.extend(
            ours.iter()
                .filter(|(path, _)| covered(path))
                .map(|(p, e)| (p.clone(), *e)),
        );
        conflicts.retain(|path| !covered(path));
        conflicts.extend(roots);
    }
    Ok(MergePlan { files, conflicts })
}

fn merge_divergent(
    store: &ObjectStore,
    base: Option<TreeEntry>,
    ours: Option<TreeEntry>,
    theirs: Option<TreeEntry>,
    branch: &str,
) -> Result<(Option<TreeEntry>, bool)> {
    let (Some(left), Some(right)) = (ours, theirs) else {
        // On a modify/delete conflict retain the modified file for resolution.
        return Ok((ours.or(theirs), true));
    };
    let mode = resolve(base.map(|e| e.mode), Some(left.mode), Some(right.mode)).flatten();
    let chosen = resolve(base.map(|e| e.id), Some(left.id), Some(right.id)).flatten();
    let (id, conflict) = match chosen {
        Some(id) => (id, false),
        None => merge_contents(store, base.map(|e| e.id), left.id, right.id, branch)?,
    };
    Ok((
        Some(TreeEntry {
            mode: mode.unwrap_or(left.mode),
            id,
        }),
        conflict || mode.is_none() || base.is_none(),
    ))
}

/// Take matching descendants, or the descendant that changed from the base.
fn resolve<T: Copy + Eq>(base: T, ours: T, theirs: T) -> Option<T> {
    if ours == theirs || theirs == base {
        Some(ours)
    } else if ours == base {
        Some(theirs)
    } else {
        None
    }
}

fn merge_contents(
    store: &ObjectStore,
    ancestor: Option<ObjectId>,
    ours: ObjectId,
    theirs: ObjectId,
    branch: &str,
) -> Result<(ObjectId, bool)> {
    let read_text = |id| -> Result<Option<String>> {
        let bytes = store.read_blob(id)?;
        Ok(String::from_utf8(bytes)
            .ok()
            .filter(|text| !text.contains('\0')))
    };
    let base = match ancestor {
        Some(id) => read_text(id)?,
        None => Some(String::new()),
    };
    let (Some(base), Some(left), Some(right)) = (base, read_text(ours)?, read_text(theirs)?) else {
        return Ok((ours, true));
    };
    // An added empty file is a distinct version from a missing file. With an
    // empty synthetic ancestor the text merger would discard that distinction.
    if ancestor.is_none() && (left.is_empty() || right.is_empty()) {
        let line_terminated = |mut text: String| {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text
        };
        let marked = format!(
            "<<<<<<< HEAD\n{}=======\n{}>>>>>>> {branch}\n",
            line_terminated(left),
            line_terminated(right)
        );
        return Ok((store.write(&Object::Blob(marked.into_bytes()))?, true));
    }
    let mut merge = TextMerge::from_lines(&base, &left, &right);
    merge.labels("base", "HEAD", branch);
    let mut bytes = Vec::new();
    merge.to_writer(&mut bytes)?;
    Ok((store.write(&Object::Blob(bytes))?, merge.is_conflicted()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::FileMode;

    use crate::Error;

    fn plan_merge(
        store: &ObjectStore,
        base: &Files,
        ours: &Files,
        theirs: &Files,
        branch: &str,
    ) -> Result<MergePlan> {
        let base = MergePlan {
            files: base.clone(),
            conflicts: BTreeSet::new(),
        };
        plan_with_base(store, &base, ours, theirs, branch)
    }

    fn merge_files(
        store: &ObjectStore,
        base: &Files,
        ours: &Files,
        theirs: &Files,
    ) -> Result<Files> {
        let plan = plan_merge(store, base, ours, theirs, "theirs")?;
        if let Some(path) = plan.conflicts.into_iter().next() {
            let prefix = format!("{path}/");
            if let Some(child) = ours
                .keys()
                .chain(theirs.keys())
                .find(|key| key.starts_with(&prefix))
            {
                return Err(Error::MergeConflict(format!("{path} and {child}")));
            }
            return Err(Error::MergeConflict(path));
        }
        Ok(plan.files)
    }

    fn snapshot(path: &str, entry: TreeEntry) -> BTreeMap<String, TreeEntry> {
        BTreeMap::from([(path.to_owned(), entry)])
    }

    fn blob(store: &ObjectStore, data: &[u8]) -> Result<TreeEntry> {
        Ok(TreeEntry {
            mode: FileMode::Regular,
            id: store.write(&Object::Blob(data.to_vec()))?,
        })
    }

    #[test]
    fn merges_disjoint_line_edits_and_executable_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let base = snapshot("script", blob(&store, b"one\r\ntwo\r\nthree")?);
        let ours = snapshot(
            "script",
            TreeEntry {
                mode: FileMode::Executable,
                ..blob(&store, b"ONE\r\ntwo\r\nthree")?
            },
        );
        let theirs = snapshot("script", blob(&store, b"one\r\ntwo\r\nTHREE")?);
        let merged = merge_files(&store, &base, &ours, &theirs)?;
        assert_eq!(merged["script"].mode, FileMode::Executable);
        assert_eq!(
            store.read_blob(merged["script"].id)?,
            b"ONE\r\ntwo\r\nTHREE"
        );
        Ok(())
    }

    #[test]
    fn combines_one_sided_binary_change_with_other_side_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let old = blob(&store, &[0xff])?;
        let new = blob(&store, &[0xfe])?;
        let base = snapshot("asset", old);
        let ours = snapshot(
            "asset",
            TreeEntry {
                mode: FileMode::Executable,
                ..old
            },
        );
        let theirs = snapshot("asset", new);
        let merged = merge_files(&store, &base, &ours, &theirs)?;
        assert_eq!(
            merged["asset"],
            TreeEntry {
                mode: FileMode::Executable,
                ..new
            }
        );
        Ok(())
    }

    #[test]
    fn rejects_overlapping_text_and_divergent_binary_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        for [base, ours, theirs] in [
            [b"base".as_slice(), b"ours", b"theirs"],
            [&[0xff], &[0xfe], &[0xfd]],
            [b"a\n\0\nb", b"A\n\0\nb", b"a\n\0\nB"],
        ] {
            let base = snapshot("f", blob(&store, base)?);
            let ours = snapshot("f", blob(&store, ours)?);
            let theirs = snapshot("f", blob(&store, theirs)?);
            assert!(
                matches!(merge_files(&store, &base, &ours, &theirs), Err(Error::MergeConflict(path)) if path == "f")
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_add_add_modify_delete_and_file_directory_collisions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let a = snapshot("f", blob(&store, b"a")?);
        let b = snapshot("f", blob(&store, b"b")?);
        let empty = BTreeMap::new();
        for (base, ours, theirs) in [(&empty, &a, &b), (&a, &empty, &b)] {
            assert!(
                matches!(merge_files(&store, base, ours, theirs), Err(Error::MergeConflict(path)) if path == "f")
            );
        }
        let nested = snapshot("f/sub/item", a["f"]);
        assert!(
            matches!(merge_files(&store, &empty, &a, &nested), Err(Error::MergeConflict(path)) if path.contains("f/sub/item"))
        );
        Ok(())
    }

    #[test]
    fn plan_collects_conflicts_and_marks_only_overlapping_text_hunks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let mut base = snapshot("story", blob(&store, b"intro\nold\ncontext\ntail")?);
        let mut ours = snapshot("story", blob(&store, b"intro\nleft\ncontext\ntail")?);
        let mut theirs = snapshot("story", blob(&store, b"intro\nright\ncontext\nnew tail")?);
        ours.insert("new".into(), blob(&store, b"")?);
        theirs.insert("new".into(), blob(&store, b"incoming")?);
        let old_binary = blob(&store, &[0xff])?;
        let our_binary = blob(&store, &[0xfe])?;
        base.insert("binary".into(), old_binary);
        ours.insert("binary".into(), our_binary);
        theirs.insert("binary".into(), blob(&store, &[0xfd])?);
        base.insert("gone".into(), old_binary);
        theirs.insert("gone".into(), our_binary);
        theirs.insert("clean".into(), old_binary);
        let plan = plan_merge(&store, &base, &ours, &theirs, "feature")?;
        assert_eq!(
            plan.conflicts.into_iter().collect::<Vec<_>>(),
            ["binary", "gone", "new", "story"]
        );
        assert_eq!(
            store.read_blob(plan.files["story"].id)?,
            b"intro\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> feature\ncontext\nnew tail"
        );
        assert_eq!(
            store.read_blob(plan.files["new"].id)?,
            b"<<<<<<< HEAD\n=======\nincoming\n>>>>>>> feature\n"
        );
        assert_eq!(plan.files["binary"], our_binary);
        assert_eq!(plan.files["gone"], our_binary);
        assert_eq!(plan.files["clean"], old_binary);
        Ok(())
    }

    #[test]
    fn structural_conflict_keeps_our_file_or_our_subtree_as_one_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let empty = Files::new();
        let file = snapshot("docs", blob(&store, b"file")?);
        let dir = snapshot("docs/sub/chapter", blob(&store, b"chapter")?);
        for (ours, theirs) in [(&file, &dir), (&dir, &file)] {
            let plan = plan_merge(&store, &empty, ours, theirs, "feature")?;
            assert_eq!(plan.conflicts, BTreeSet::from(["docs".to_owned()]));
            assert_eq!(&plan.files, ours);
        }
        Ok(())
    }

    #[test]
    fn ambiguous_virtual_base_requires_actual_agreement_in_its_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let left = blob(&store, b"left")?;
        let right = blob(&store, b"right")?;
        let ours = BTreeMap::from([
            ("dir/shared".into(), right),
            ("dir/edited".into(), left),
            ("dir/survives".into(), left),
        ]);
        let theirs = BTreeMap::from([
            ("dir/shared".into(), right),
            ("dir/edited".into(), right),
            ("direct".into(), right),
        ]);
        let base = MergePlan {
            files: ours.clone(),
            conflicts: BTreeSet::from(["dir".into()]),
        };
        let plan = plan_with_base(&store, &base, &ours, &theirs, "topic")?;
        assert_eq!(
            plan.conflicts,
            BTreeSet::from(["dir/edited".into(), "dir/survives".into()])
        );
        assert_eq!(plan.files["dir/shared"], right);
        assert_eq!(plan.files["dir/survives"], left);
        assert_eq!(plan.files["direct"], right);
        assert_eq!(
            store.read_blob(plan.files["dir/edited"].id)?,
            b"<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> topic\n"
        );
        Ok(())
    }
}
