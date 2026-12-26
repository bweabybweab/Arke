// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Everything supplies candidate paths. Arke owns matching, visibility and ranking.

use crate::platform::everything as ipc;
use arke_core::dirsize::Profiles;
use arke_core::index::{BuildRules, ExternalMatcher, IndexHit, Seen};
use arke_core::{Entry, EntryKind, Fs, index, index_query as iq, rank};
use iq::{BestBy, NameMatch};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
mod tests;

fn candidate_pattern(roots: &[PathBuf], q: &iq::Query) -> String {
    let letters: String = roots.iter().filter_map(|r| super::drive_of(r)).collect();
    // Once the last separator is found, never retry the leaf tests on each ancestor.
    let mut pattern = format!(r"^[{letters}]:\\(?:.*\\)?+");
    let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
    if !q.ext.is_empty() && q.ext.iter().all(|e| plain(e)) {
        pattern.push_str(&format!(r"(?=[^\\]*\.(?:{})$)", q.ext.join("|")));
    }
    let leaf = q.text.rsplit(['\\', '/']).next().unwrap_or_default();
    if let Some(term) = leaf
        .split_ascii_whitespace()
        .map(|s| s.strip_prefix('\'').unwrap_or(s))
        .filter(|s| plain(s))
        .max_by_key(|s| s.len())
    {
        let term = if q.names == NameMatch::Exact {
            term
        } else {
            &term[..1]
        };
        pattern.push_str(&format!(r"(?=[^\\]*?(?:{term}|[^\x00-\x7f]))"));
    }
    pattern.push_str(r"[^\\]+$");
    pattern
}

pub(super) struct Source {
    pub(super) roots: Vec<PathBuf>,
    fs: Arc<dyn Fs>,
    profiles: Profiles,
    pub(super) rules: RwLock<Arc<BuildRules>>,
    pub(super) failed: AtomicBool,
    pub(super) failure: flume::Sender<()>,
    pub(super) query: Query,
}

type Query = fn(&str, BestBy, &AtomicBool, &mut dyn FnMut(ipc::Item) -> bool) -> io::Result<bool>;

impl Source {
    pub(super) fn new(
        roots: Vec<PathBuf>,
        fs: Arc<dyn Fs>,
        profiles: Profiles,
        rules: BuildRules,
        failure: flume::Sender<()>,
    ) -> Self {
        Self {
            roots,
            fs,
            profiles,
            rules: RwLock::new(Arc::new(rules)),
            failed: AtomicBool::new(false),
            failure,
            query: ipc::query,
        }
    }

    pub(super) fn present(&self, path: &Path, cancel: &AtomicBool) -> Option<Seen> {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let rules = Arc::clone(&self.rules.read());
        let mut rows = Rows::new(self, &rules, cancel);
        let path = rows.normalize(path.to_owned())?;
        if !rows.allowed(&path) || cancel.load(Ordering::Acquire) {
            return None;
        }
        let entry = self.fs.stat(&path).ok()?;
        (!cancel.load(Ordering::Acquire)).then(|| Seen::of(&entry))
    }

    pub(super) fn search(
        &self,
        query: &iq::Query,
        limit: usize,
        show_hidden: bool,
        signals: &rank::RankSignals,
        cancel: &AtomicBool,
    ) -> io::Result<(Vec<IndexHit>, bool)> {
        self.run(query, limit, show_hidden, signals, cancel, self.query)
    }

    fn run(
        &self,
        query: &iq::Query,
        limit: usize,
        show_hidden: bool,
        signals: &rank::RankSignals,
        cancel: &AtomicBool,
        fetch: Query,
    ) -> io::Result<(Vec<IndexHit>, bool)> {
        let Some(mut matcher) = ExternalMatcher::new(query, show_hidden) else {
            return Ok((Vec::new(), false));
        };
        let rules = Arc::clone(&self.rules.read());
        let mut rows = Rows::new(self, &rules, cancel);
        let mut winners = Vec::new();
        let mut batch = Vec::new();
        let flush = |winners: &mut Vec<IndexHit>, batch: &mut Vec<IndexHit>| {
            if batch.is_empty() {
                return;
            }
            let mut known = HashSet::new();
            batch.retain(|hit| known.insert(arke_core::path::key(&hit.path)));
            *winners = rank::merge(
                std::mem::take(winners),
                std::mem::take(batch),
                query,
                signals,
                limit,
            );
        };
        let sort = if query.best == BestBy::Match && query.text.is_empty() {
            BestBy::Newest
        } else {
            query.best
        };
        let mut count = 0;
        let complete = fetch(
            &candidate_pattern(&self.roots, query),
            sort,
            cancel,
            &mut |item| {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                if let Some(hit) = rows.hit(item, &mut matcher) {
                    batch.push(hit);
                }
                count += 1;
                if count == 1024 {
                    flush(&mut winners, &mut batch);
                    rows.parents.clear();
                    count = 0;
                }
                true
            },
        )?;
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        flush(&mut winners, &mut batch);
        Ok((winners, !complete))
    }
}

struct Rows<'a> {
    source: &'a Source,
    rules: &'a BuildRules,
    cancel: &'a AtomicBool,
    parents: HashMap<PathBuf, bool>,
}

impl<'a> Rows<'a> {
    fn new(source: &'a Source, rules: &'a BuildRules, cancel: &'a AtomicBool) -> Self {
        Self {
            source,
            rules,
            cancel,
            parents: HashMap::new(),
        }
    }

    fn valid(&self, path: &Path) -> bool {
        let Some(s) = path.to_str() else {
            return false;
        };
        matches!(s.as_bytes(), [b'A'..=b'Z', b':', b'\\', ..])
            && s[3..]
                .split('\\')
                .all(|part| arke_core::path::validate_file_name(part).is_ok())
            && path.parent().is_some_and(|dir| {
                index::is_indexable(&self.source.roots, dir) && !self.source.profiles.hidden(dir)
            })
            && !self.rules.is_inside_excluded(path)
    }

    fn parents_allowed(&mut self, path: &Path) -> bool {
        let mut prefix = PathBuf::new();
        for part in path.parent().into_iter().flat_map(Path::components) {
            prefix.push(part);
            if prefix.file_name().is_none() {
                continue;
            }
            if self.cancel.load(Ordering::Relaxed) {
                return false;
            }
            if let Some(&allowed) = self.parents.get(&prefix) {
                if !allowed {
                    return false;
                }
                continue;
            }
            let fs = &self.source.fs;
            let allowed = fs.stat(&prefix).is_ok_and(|e| index::lists_into(&e))
                && !self.rules.skips_folder(
                    &part.as_os_str().to_string_lossy().to_lowercase(),
                    || prefix.clone(),
                    |marks| {
                        self.cancel.load(Ordering::Relaxed)
                            || prefix.parent().is_none_or(|dir| {
                                fs.read_dir(dir).map_or(true, |mut entries| {
                                    entries.any(|entry| {
                                        self.cancel.load(Ordering::Relaxed)
                                            || entry.map_or(true, |e| {
                                                e.kind != EntryKind::Dir && marks(&e.sort_key)
                                            })
                                    })
                                })
                            })
                    },
                );
            self.parents.insert(prefix.clone(), allowed);
            if !allowed {
                return false;
            }
        }
        true
    }

    fn allowed(&mut self, path: &Path) -> bool {
        self.valid(path) && self.parents_allowed(path)
    }

    fn normalize(&self, mut path: PathBuf) -> Option<PathBuf> {
        if let Some([c @ b'a'..=b'z', b':', b'\\', ..]) = path.to_str().map(str::as_bytes) {
            let root = self
                .source
                .roots
                .iter()
                .find(|r| super::drive_of(r) == Some(char::from(c.to_ascii_uppercase())))?;
            let text = path.to_str()?;
            path = PathBuf::from(format!("{}{}", root.to_str()?, &text[3..]));
        }
        Some(path)
    }

    fn hit(&mut self, item: ipc::Item, matcher: &mut ExternalMatcher<'_>) -> Option<IndexHit> {
        let path = self.normalize(item.path)?;
        if !self.valid(&path) {
            return None;
        }
        let complete = item
            .size
            .or(item.is_dir.then_some(0))
            .zip(item.modified)
            .zip(item.attributes);
        if let Some(((size, modified), attributes)) = complete {
            let hit = matcher.hit(path, item.is_dir, |path| {
                let kind = if item.is_dir {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                };
                Some(Seen::of(&Entry::new(
                    path.file_name()?.to_str()?,
                    kind,
                    size,
                    Some(modified),
                    attributes,
                )))
            })?;
            self.parents_allowed(&hit.path).then_some(hit)
        } else {
            matcher.hit(path, item.is_dir, |path| {
                if !self.parents_allowed(path) || self.cancel.load(Ordering::Relaxed) {
                    return None;
                }
                Some(Seen::of(&self.source.fs.stat(path).ok()?))
            })
        }
    }
}
