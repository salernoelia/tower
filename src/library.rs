//! The open folder: items in custom order, ratings, and per-folder persistence.

use crate::loader::ImageInfo;
use crate::faces::Faces;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub type ItemId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Image,
    Raw,
    Other,
}

impl Kind {
    pub fn is_visual(self) -> bool {
        matches!(self, Kind::Image | Kind::Raw)
    }
}

pub fn kind_of(ext: &str) -> Kind {
    match ext {
        "jpg" | "jpeg" | "jpe" | "png" | "gif" | "webp" | "tif" | "tiff" | "bmp" => Kind::Image,
        e if crate::raw::is_raw_ext(e) => Kind::Raw,
        _ => Kind::Other,
    }
}

const SIDECAR_EXTS: &[&str] = &["xmp"];
const IGNORED_NAMES: &[&str] = &["thumbs.db", "desktop.ini"];

#[derive(Debug, Clone)]
pub struct Item {
    pub id: ItemId,
    pub path: PathBuf,
    pub name: String,
    /// Lowercase extension without the dot.
    pub ext: String,
    pub kind: Kind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub info: Option<ImageInfo>,
    pub rating: u8,
    pub rejected: bool,
    /// Face index result; None until indexed or after the file changed.
    pub faces: Option<Faces>,
}

impl Item {
    pub fn from_path(id: ItemId, path: PathBuf) -> Option<Self> {
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let name = path.file_name()?.to_string_lossy().to_string();
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        Some(Self {
            id,
            kind: kind_of(&ext),
            name,
            ext,
            size: meta.len(),
            modified: meta.modified().ok(),
            path,
            info: None,
            rating: 0,
            rejected: false,
            faces: None,
        })
    }

    pub fn set_path(&mut self, path: PathBuf) {
        self.name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        self.ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        self.kind = kind_of(&self.ext);
        self.path = path;
    }

    pub fn restat(&mut self) {
        if let Ok(meta) = fs::metadata(&self.path) {
            let before = self.stamp();
            self.size = meta.len();
            self.modified = meta.modified().ok();
            if self.stamp() != before {
                self.faces = None;
            }
        }
    }

    /// Identifies the file content for cached analysis results.
    pub fn stamp(&self) -> (u64, u64) {
        let ms = self
            .modified
            .and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        (self.size, ms)
    }

    pub fn taken(&self) -> Option<chrono::NaiveDateTime> {
        self.info.as_ref().and_then(|i| i.taken)
    }

    /// Capture date, falling back to file modification time.
    pub fn date(&self) -> Option<chrono::NaiveDateTime> {
        self.taken().or_else(|| {
            self.modified
                .map(|m| chrono::DateTime::<chrono::Local>::from(m).naive_local())
        })
    }
}

/// Numeric-aware, case-insensitive comparison ("IMG_2" < "IMG_10").
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    bi.next();
                }
                let ta = na.trim_start_matches('0');
                let tb = nb.trim_start_matches('0');
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FolderStore {
    #[serde(default)]
    dir: String,
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    ratings: HashMap<String, (u8, bool)>,
    /// name -> (size, mtime ms, faces)
    #[serde(default)]
    faces: HashMap<String, (u64, u64, Faces)>,
}

fn store_path(dir: &Path) -> PathBuf {
    use sha1::{Digest, Sha1};
    let hash = Sha1::digest(dir.to_string_lossy().as_bytes());
    let hex: String = hash.iter().take(10).map(|b| format!("{b:02x}")).collect();
    crate::config::config_dir().join("folders").join(format!("{hex}.json"))
}

#[derive(Default)]
pub struct Library {
    pub dir: Option<PathBuf>,
    pub items: Vec<Item>,
    next_id: ItemId,
    pub dirty: bool,
}

pub fn scan_dir(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || IGNORED_NAMES.contains(&name.to_lowercase().as_str()) {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if SIDECAR_EXTS.contains(&ext.as_str()) || !kind_of(&ext).is_visual() {
            continue;
        }
        if path.is_file() {
            out.push(path);
        }
    }
    Ok(out)
}

impl Library {
    pub fn open(&mut self, dir: &Path) -> std::io::Result<()> {
        let paths = scan_dir(dir)?;
        let store: FolderStore = fs::read_to_string(store_path(dir))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut items: Vec<Item> = paths
            .into_iter()
            .filter_map(|p| {
                self.next_id += 1;
                Item::from_path(self.next_id, p)
            })
            .collect();
        for it in &mut items {
            if let Some((r, rej)) = store.ratings.get(&it.name) {
                it.rating = (*r).min(5);
                it.rejected = *rej;
            }
            if let Some((size, ms, f)) = store.faces.get(&it.name) {
                if (*size, *ms) == it.stamp() {
                    it.faces = Some(f.clone());
                }
            }
        }
        let rank: HashMap<&str, usize> = store
            .order
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_str(), i))
            .collect();
        items.sort_by(|a, b| match (rank.get(a.name.as_str()), rank.get(b.name.as_str())) {
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => natural_cmp(&a.name, &b.name),
        });

        self.dir = Some(dir.to_path_buf());
        self.items = items;
        self.dirty = false;
        Ok(())
    }

    pub fn close(&mut self) {
        self.save();
        self.dir = None;
        self.items.clear();
    }

    /// Re-reads the folder. Keeps known items (and their ids), appends new files, drops missing.
    /// Returns ids of newly added items, or None if nothing changed.
    pub fn rescan(&mut self) -> Option<Vec<ItemId>> {
        let dir = self.dir.clone()?;
        let paths = scan_dir(&dir).ok()?;
        let present: HashSet<&PathBuf> = paths.iter().collect();
        let before = self.items.len();
        self.items.retain(|it| present.contains(&it.path));
        let removed = before != self.items.len();
        let known: HashSet<PathBuf> = self.items.iter().map(|i| i.path.clone()).collect();
        let mut new_paths: Vec<PathBuf> = paths.into_iter().filter(|p| !known.contains(p)).collect();
        new_paths.sort_by(|a, b| {
            natural_cmp(
                &a.file_name().unwrap_or_default().to_string_lossy(),
                &b.file_name().unwrap_or_default().to_string_lossy(),
            )
        });
        let mut added = Vec::new();
        for p in new_paths {
            self.next_id += 1;
            if let Some(it) = Item::from_path(self.next_id, p) {
                added.push(it.id);
                self.items.push(it);
            }
        }
        // Pick up external edits (size / mtime changes).
        let mut changed = false;
        for it in &mut self.items {
            let (s, m) = (it.size, it.modified);
            it.restat();
            if it.size != s || it.modified != m {
                it.info = None;
                changed = true;
            }
        }
        if removed || !added.is_empty() || changed {
            self.dirty = true;
            Some(added)
        } else {
            None
        }
    }

    pub fn index_of(&self, id: ItemId) -> Option<usize> {
        self.items.iter().position(|i| i.id == id)
    }

    pub fn get(&self, id: ItemId) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn get_mut(&mut self, id: ItemId) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    pub fn order(&self) -> Vec<ItemId> {
        self.items.iter().map(|i| i.id).collect()
    }

    /// Restores an order snapshot. Unknown ids are ignored, items missing from the
    /// snapshot keep their relative order at the end.
    pub fn set_order(&mut self, ids: &[ItemId]) {
        let rank: HashMap<ItemId, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        self.items
            .sort_by_key(|it| rank.get(&it.id).copied().unwrap_or(usize::MAX));
        self.dirty = true;
    }

    /// Moves `ids` (keeping their current relative order) so they sit right before `before`,
    /// or at the end when `before` is None.
    pub fn move_ids(&mut self, ids: &[ItemId], before: Option<ItemId>) {
        let moving: HashSet<ItemId> = ids.iter().copied().collect();
        // Dropping onto a moving item means "right here": anchor to the next stationary one.
        let before = before.and_then(|b| {
            let start = self.index_of(b)?;
            self.items[start..]
                .iter()
                .find(|it| !moving.contains(&it.id))
                .map(|it| it.id)
        });
        let (moved, mut rest): (Vec<Item>, Vec<Item>) =
            self.items.drain(..).partition(|it| moving.contains(&it.id));
        let at = before
            .and_then(|b| rest.iter().position(|it| it.id == b))
            .unwrap_or(rest.len());
        rest.splice(at..at, moved);
        self.items = rest;
        self.dirty = true;
    }

    pub fn remove(&mut self, id: ItemId) -> Option<(usize, Item)> {
        let idx = self.index_of(id)?;
        self.dirty = true;
        Some((idx, self.items.remove(idx)))
    }

    pub fn insert(&mut self, idx: usize, item: Item) {
        let idx = idx.min(self.items.len());
        self.items.insert(idx, item);
        self.dirty = true;
    }

    pub fn save(&mut self) {
        let Some(dir) = &self.dir else { return };
        if !self.dirty {
            return;
        }
        let store = FolderStore {
            dir: dir.to_string_lossy().to_string(),
            order: self.items.iter().map(|i| i.name.clone()).collect(),
            ratings: self
                .items
                .iter()
                .filter(|i| i.rating > 0 || i.rejected)
                .map(|i| (i.name.clone(), (i.rating, i.rejected)))
                .collect(),
            faces: self
                .items
                .iter()
                .filter_map(|i| {
                    let (size, ms) = i.stamp();
                    Some((i.name.clone(), (size, ms, i.faces.clone()?)))
                })
                .collect(),
        };
        let path = store_path(dir);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string(&store) {
            let _ = fs::write(path, json);
        }
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["IMG_10.jpg", "img_2.jpg", "IMG_1.jpg", "a.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["a.jpg", "IMG_1.jpg", "img_2.jpg", "IMG_10.jpg"]);
    }

    fn lib_with(n: u64) -> Library {
        let mut lib = Library::default();
        for i in 1..=n {
            lib.items.push(Item {
                id: i,
                path: PathBuf::from(format!("/x/{i}.jpg")),
                name: format!("{i}.jpg"),
                ext: "jpg".into(),
                kind: Kind::Image,
                size: 0,
                modified: None,
                info: None,
                rating: 0,
                rejected: false,
                faces: None,
            });
        }
        lib
    }

    #[test]
    fn move_block_before_and_to_end() {
        let mut lib = lib_with(6);
        lib.move_ids(&[2, 5], Some(1));
        assert_eq!(lib.order(), vec![2, 5, 1, 3, 4, 6]);
        lib.move_ids(&[2, 1], None);
        assert_eq!(lib.order(), vec![5, 3, 4, 6, 2, 1]);
        lib.move_ids(&[3], Some(3));
        assert_eq!(lib.order(), vec![5, 3, 4, 6, 2, 1]);
        lib.move_ids(&[2, 1], Some(2));
        assert_eq!(lib.order(), vec![5, 3, 4, 6, 2, 1]);
        lib.set_order(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(lib.order(), vec![1, 2, 3, 4, 5, 6]);
    }
}
