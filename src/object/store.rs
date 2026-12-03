use std::{fs, path::PathBuf};

use tempfile::NamedTempFile;

use super::{Commit, Object, ObjectId, Tree};
use crate::{Error, Result};

pub struct ObjectStore {
    objects_dir: PathBuf,
}

impl ObjectStore {
    pub fn new(objects_dir: PathBuf) -> Self {
        Self { objects_dir }
    }

    fn path(&self, id: ObjectId) -> PathBuf {
        let hex = id.to_string();
        self.objects_dir.join(&hex[..2]).join(&hex[2..])
    }

    pub fn id_for(object: &Object) -> Result<ObjectId> {
        Ok(ObjectId::digest(&postcard::to_stdvec(object)?))
    }

    pub fn write(&self, object: &Object) -> Result<ObjectId> {
        let bytes = postcard::to_stdvec(object)?;
        let id = ObjectId::digest(&bytes);
        let path = self.path(id);
        if path.is_file() {
            return Ok(id);
        }
        let dir = path
            .parent()
            .expect("object path includes its fan-out directory");
        fs::create_dir_all(dir)?;
        let mut temp = NamedTempFile::new_in(dir)?;
        zstd::stream::copy_encode(bytes.as_slice(), &mut temp, 0)?;
        temp.persist(path).map_err(|err| err.error)?;
        Ok(id)
    }

    pub fn read(&self, id: ObjectId) -> Result<Object> {
        let file = fs::File::open(self.path(id))?;
        let bytes = zstd::stream::decode_all(file).map_err(|_| Error::CorruptObject(id))?;
        if ObjectId::digest(&bytes) != id {
            return Err(Error::CorruptObject(id));
        }
        let (object, remaining) =
            postcard::take_from_bytes(&bytes).map_err(|_| Error::CorruptObject(id))?;
        if !remaining.is_empty() {
            return Err(Error::CorruptObject(id));
        }
        Ok(object)
    }

    pub fn read_commit(&self, id: ObjectId) -> Result<Commit> {
        match self.read(id)? {
            Object::Commit(commit) => Ok(commit),
            _ => Err(Error::InvalidData(format!("expected a commit at {id}"))),
        }
    }

    pub fn read_tree(&self, id: ObjectId) -> Result<Tree> {
        match self.read(id)? {
            Object::Tree(tree) => Ok(tree),
            _ => Err(Error::InvalidData(format!("expected a tree at {id}"))),
        }
    }

    pub fn read_blob(&self, id: ObjectId) -> Result<Vec<u8>> {
        self.read(id)?.into_blob()
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    #[test]
    fn stores_compressed_postcard_bytes_and_reuses_existing_object() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::new(dir.path().join("objects"));
        let blob = Object::Blob(vec![0, 0xff, b'x']);
        let bytes = postcard::to_stdvec(&blob).unwrap();
        let hex = blake3::hash(&bytes).to_hex();
        let path = dir.path().join("objects").join(&hex[..2]).join(&hex[2..]);
        let id = store.write(&blob).unwrap();
        assert_eq!(id.to_string(), hex.as_str());
        assert_eq!(ObjectStore::id_for(&blob).unwrap(), id);
        assert_eq!(
            zstd::decode_all(fs::File::open(&path).unwrap()).unwrap(),
            bytes
        );
        assert_eq!(store.read(id).unwrap(), blob);

        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let original_time = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(store.write(&blob).unwrap(), id);
        assert_eq!(
            fs::metadata(path).unwrap().modified().unwrap(),
            original_time
        );
    }

    #[test]
    fn detects_hash_mismatch_after_valid_compressed_content_is_substituted() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::new(dir.path().join("objects"));
        let original = store.write(&Object::Blob(vec![1])).unwrap();
        let replacement = store.write(&Object::Blob(vec![2])).unwrap();
        fs::copy(store.path(replacement), store.path(original)).unwrap();
        assert!(matches!(store.read(original), Err(Error::CorruptObject(id)) if id == original));
    }
}
