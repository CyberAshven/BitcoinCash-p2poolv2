// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A copy of every pending payout tree in a folder beside the share-chain
//! store, so that a fresh store does not lose a tree whose coins wait for it.
//!
//! A tree's coins can be spent only with its payee list
//! (`store::payout_tree`). The store keeps that list from the found block
//! until the tree settles, about 17 hours with one-minute blocks. But every
//! share-chain rule change so far has been a flag day: operators delete the
//! store directory and every node starts a new share chain, so no node
//! validates the old found share again and no store holds its tree. Its
//! coins would wait, locked to the payees, until someone rebuilt the list.
//!
//! The payout tree executor keeps one file per pending tree in this folder,
//! `<coinbase txid>.tree`, holding the same bytes as the store's record. It
//! writes the file when it keeps a tree, and on each new tip for any pending
//! tree the folder lacks (a found block's tree goes into the store before the
//! executor sees it); it removes the file once the tree is executed or its
//! block expires unknown. At start-up it puts every file back into the
//! store, which leaves a record it already holds as it is. The folder sits
//! beside the store, as the node key and the peer book do, so deleting the
//! store directory keeps it.
//!
//! A file is written to a temporary file and renamed, so a crash leaves the
//! old file or none. A file that cannot be read, does not decode, or is not
//! named for its own coinbase is logged and skipped.

use crate::store::payout_tree::StoredPayoutTree;
use bitcoin::Txid;
use bitcoin::consensus::encode;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tracing::warn;

/// The extension of a saved tree's file.
const TREE_FILE_EXTENSION: &str = "tree";

/// The folder of saved pending payout trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayoutTreeFolder {
    path: PathBuf,
}

impl PayoutTreeFolder {
    /// The folder at `path`. Nothing is created until a tree is saved.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Where the folder is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file of the tree of `coinbase_txid`.
    fn file(&self, coinbase_txid: &Txid) -> PathBuf {
        self.path
            .join(format!("{coinbase_txid}.{TREE_FILE_EXTENSION}"))
    }

    /// Whether the folder holds the tree of `coinbase_txid`.
    pub fn holds(&self, coinbase_txid: &Txid) -> bool {
        self.file(coinbase_txid).is_file()
    }

    /// Save `tree`, through a temporary file synced and renamed over the
    /// tree's file, creating the folder when it does not exist.
    pub fn save(&self, tree: &StoredPayoutTree) -> io::Result<()> {
        let path = self.file(&tree.coinbase_txid);
        let temporary = path.with_extension(format!("{TREE_FILE_EXTENSION}.tmp"));
        fs::create_dir_all(&self.path)?;
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&encode::serialize(tree))?;
        file.sync_all()?;
        fs::rename(&temporary, &path)
    }

    /// Remove the tree of `coinbase_txid`. A file already gone is not an
    /// error.
    pub fn remove(&self, coinbase_txid: &Txid) -> io::Result<()> {
        match fs::remove_file(self.file(coinbase_txid)) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            removed => removed,
        }
    }

    /// Every tree the folder holds, in no particular order. A folder that
    /// does not exist holds none. A file that cannot be read, does not
    /// decode, or is not named for its own coinbase txid is logged and
    /// skipped; temporary files are not read.
    pub fn trees(&self) -> io::Result<Vec<StoredPayoutTree>> {
        let entries = match fs::read_dir(&self.path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        Ok(entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == TREE_FILE_EXTENSION)
            })
            .filter_map(|path| read_tree(&path))
            .collect())
    }
}

/// The tree saved at `path`, or `None`, logged, when the file cannot be
/// read, does not decode, or is named for another coinbase.
fn read_tree(path: &Path) -> Option<StoredPayoutTree> {
    let named = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| Txid::from_str(stem).ok());
    let tree = fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            encode::deserialize::<StoredPayoutTree>(&bytes).map_err(|error| error.to_string())
        });
    match (named, tree) {
        (Some(named), Ok(tree)) if named == tree.coinbase_txid => Some(tree),
        (_, Ok(tree)) => {
            warn!(
                "Skipped saved payout tree {}: it holds the tree of coinbase {}",
                path.display(),
                tree.coinbase_txid
            );
            None
        }
        (_, Err(error)) => {
            warn!("Skipped saved payout tree {}: {error}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounting::payout::payout_tree::{PayoutTree, TreePayee};
    use bitcoin::hashes::Hash;
    use bitcoin::{BlockHash, PubkeyHash, ScriptBuf};
    use tempfile::tempdir;

    fn stored(byte: u8) -> StoredPayoutTree {
        let payees: Vec<TreePayee> = (1..=3u8)
            .map(|number| TreePayee {
                script_pubkey: ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([number; 20])),
                amount: 100_000 * u64::from(number),
            })
            .collect();
        StoredPayoutTree::new(
            &PayoutTree::build(payees).unwrap(),
            Txid::from_byte_array([byte; 32]),
            4,
            BlockHash::from_byte_array([0x22; 32]),
            900_000,
            BlockHash::from_byte_array([0x33; 32]),
        )
    }

    #[test]
    fn a_saved_tree_is_read_back() {
        let directory = tempdir().unwrap();
        let folder = PayoutTreeFolder::new(directory.path().join("payout_trees"));
        let tree = stored(1);

        folder.save(&tree).unwrap();

        assert!(folder.holds(&tree.coinbase_txid));
        assert_eq!(folder.trees().unwrap(), vec![tree]);
    }

    #[test]
    fn saving_a_tree_again_replaces_its_file() {
        let directory = tempdir().unwrap();
        let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
        let tree = stored(1);

        folder.save(&tree).unwrap();
        folder.save(&tree).unwrap();

        assert_eq!(folder.trees().unwrap(), vec![tree]);
    }

    #[test]
    fn a_removed_tree_is_gone_and_removing_it_again_is_not_an_error() {
        let directory = tempdir().unwrap();
        let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
        let tree = stored(1);
        folder.save(&tree).unwrap();

        folder.remove(&tree.coinbase_txid).unwrap();
        folder.remove(&tree.coinbase_txid).unwrap();

        assert!(!folder.holds(&tree.coinbase_txid));
        assert!(folder.trees().unwrap().is_empty());
    }

    #[test]
    fn a_folder_that_does_not_exist_holds_no_trees() {
        let directory = tempdir().unwrap();
        let folder = PayoutTreeFolder::new(directory.path().join("never_made"));

        assert!(folder.trees().unwrap().is_empty());
    }

    #[test]
    fn a_truncated_file_is_skipped() {
        let directory = tempdir().unwrap();
        let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
        let tree = stored(1);
        folder.save(&tree).unwrap();
        let path = folder.file(&tree.coinbase_txid);
        let mut bytes = fs::read(&path).unwrap();
        bytes.pop();
        fs::write(&path, bytes).unwrap();

        assert!(folder.trees().unwrap().is_empty());
    }

    #[test]
    fn a_file_named_for_another_coinbase_is_skipped() {
        let directory = tempdir().unwrap();
        let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
        let tree = stored(1);
        folder.save(&tree).unwrap();
        fs::rename(
            folder.file(&tree.coinbase_txid),
            folder.file(&Txid::from_byte_array([2; 32])),
        )
        .unwrap();

        assert!(folder.trees().unwrap().is_empty());
    }

    #[test]
    fn a_temporary_file_is_not_read() {
        let directory = tempdir().unwrap();
        let folder = PayoutTreeFolder::new(directory.path().to_path_buf());
        let tree = stored(1);
        folder.save(&tree).unwrap();
        let path = folder.file(&tree.coinbase_txid);
        fs::rename(&path, path.with_extension("tree.tmp")).unwrap();

        assert!(folder.trees().unwrap().is_empty());
    }
}
