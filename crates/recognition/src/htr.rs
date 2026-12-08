//! Handwriting v2: multi-line vector segmentation + 8-feature RoPE Conformer-CTC + Bigram LM beam search.
use crate::{
    frec::FrecFile,
    ops::{RopeTable, conformer_block, conv1d, layer_norm, linear},
};
use flate2::read::GzDecoder;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::BufReader,
    path::Path,
};

const FEATURE_DIM: usize = 8;
const MAX_POINTS: usize = 1024;
const DEL1_BUCKET_CAP: usize = 16;

/// Common multi-character handwriting visual confusions (ligatures, splits, strokes).
const MULTI_CHAR_CONFUSIONS: &[(&str, &str)] = &[
    ("rn", "m"),
    ("m", "rn"),
    ("nn", "m"),
    ("m", "nn"),
    ("cl", "d"),
    ("d", "cl"),
    ("vv", "w"),
    ("w", "vv"),
    ("ri", "n"),
    ("n", "ri"),
    ("ir", "n"),
    ("n", "ir"),
    ("rr", "n"),
    ("n", "rr"),
    ("ii", "u"),
    ("u", "ii"),
    ("ll", "tt"),
    ("tt", "ll"),
    ("ll", "tl"),
    ("in", "m"),
    ("m", "in"),
    ("ni", "m"),
    ("m", "ni"),
    ("ui", "m"),
    ("m", "ui"),
    ("iu", "m"),
    ("m", "iu"),
    ("lo", "b"),
    ("b", "lo"),
    ("le", "b"),
    ("b", "le"),
    ("li", "h"),
    ("h", "li"),
    ("ci", "a"),
    ("a", "ci"),
    ("ce", "a"),
    ("a", "ce"),
    ("ce", "nce"),
    ("e", "ce"),
    ("st", "sc"),
    ("sc", "st"),
    ("ci", "oo"),
    ("oo", "w"),
    ("w", "oo"),
    ("ev", "w"),
    ("iv", "w"),
    ("rv", "w"),
    ("ol", "d"),
    ("d", "ol"),
];

/// Flat streaming collector for `{ word: count }` JSON maps, avoiding per-key
/// `String` heap allocations and temporary `HashMap` tables during LM load.
#[derive(Default)]
struct FlatCountMap {
    arena: Vec<u8>,
    entries: Vec<(u32, u16, u32)>,
}

impl<'de> serde::Deserialize<'de> for FlatCountMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVis;
        impl<'de> serde::de::Visitor<'de> for MapVis {
            type Value = FlatCountMap;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of strings to u32 counts")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                struct KeySeed<'a>(&'a mut Vec<u8>);
                impl<'de> serde::de::DeserializeSeed<'de> for KeySeed<'_> {
                    type Value = Option<(u32, u16)>;
                    fn deserialize<D: serde::Deserializer<'de>>(
                        self,
                        deserializer: D,
                    ) -> Result<Self::Value, D::Error> {
                        struct StrVis<'a>(&'a mut Vec<u8>);
                        impl<'de> serde::de::Visitor<'de> for StrVis<'_> {
                            type Value = Option<(u32, u16)>;
                            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                                f.write_str("a string key")
                            }
                            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                                let Ok(len) = u16::try_from(v.len()) else {
                                    return Ok(None);
                                };
                                let Ok(off) = u32::try_from(self.0.len()) else {
                                    return Ok(None);
                                };
                                self.0.extend_from_slice(v.as_bytes());
                                Ok(Some((off, len)))
                            }
                        }
                        deserializer.deserialize_str(StrVis(self.0))
                    }
                }
                let mut out = FlatCountMap::default();
                while let Some(key) = map.next_key_seed(KeySeed(&mut out.arena))? {
                    let count: u32 = map.next_value()?;
                    if let Some((off, len)) = key {
                        out.entries.push((off, len, count));
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(MapVis)
    }
}

/// Flat streaming collector for fixed-byte character n-gram JSON maps (`char3`/`char4`).
struct FixedNgramMap<const N: usize>(Vec<([u8; N], u32)>);

impl<const N: usize> Default for FixedNgramMap<N> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<'de, const N: usize> serde::Deserialize<'de> for FixedNgramMap<N> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVis<const N: usize>;
        impl<'de, const N: usize> serde::de::Visitor<'de> for MapVis<N> {
            type Value = FixedNgramMap<N>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of fixed-length n-gram strings to u32 counts")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                struct KeySeed<const N: usize>;
                impl<'de, const N: usize> serde::de::DeserializeSeed<'de> for KeySeed<N> {
                    type Value = Option<[u8; N]>;
                    fn deserialize<D: serde::Deserializer<'de>>(
                        self,
                        deserializer: D,
                    ) -> Result<Self::Value, D::Error> {
                        struct StrVis<const N: usize>;
                        impl<'de, const N: usize> serde::de::Visitor<'de> for StrVis<N> {
                            type Value = Option<[u8; N]>;
                            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                                f.write_str("an n-gram string key")
                            }
                            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                                Ok(<[u8; N]>::try_from(v.as_bytes()).ok())
                            }
                        }
                        deserializer.deserialize_str(StrVis::<N>)
                    }
                }
                let mut entries = Vec::new();
                while let Some(key) = map.next_key_seed(KeySeed::<N>)? {
                    let count: u32 = map.next_value()?;
                    if let Some(bytes) = key {
                        entries.push((bytes, count));
                    }
                }
                Ok(FixedNgramMap(entries))
            }
        }
        deserializer.deserialize_map(MapVis::<N>)
    }
}

#[derive(Deserialize)]
struct LmStatsRaw {
    total_words: u64,
    words: FlatCountMap,
    words_lower: FlatCountMap,
    #[serde(default)]
    bigrams: FlatCountMap,
    #[serde(default)]
    char4: FixedNgramMap<4>,
    #[serde(default)]
    char3: FixedNgramMap<3>,
}

const BOS_ID: u32 = u32::MAX;

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
fn fnv1a_64_without(bytes: &[u8], skip: usize) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in &bytes[..skip] {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    for &b in &bytes[skip + 1..] {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// True iff `del` equals `full` with exactly one byte removed.
#[inline]
fn is_del1_of(del: &[u8], full: &[u8]) -> bool {
    if full.len() != del.len() + 1 {
        return false;
    }
    let mut i = 0;
    while i < del.len() && del[i] == full[i] {
        i += 1;
    }
    del[i..] == full[i + 1..]
}

struct WordLpTable {
    arena: Vec<u8>,
    entries: Vec<(u32, u16, f32)>,
}

impl WordLpTable {
    fn from_flat(mut map: FlatCountMap, log_tot: f32) -> Self {
        let mut entries: Vec<(u32, u16, f32)> = map
            .entries
            .into_iter()
            .map(|(off, len, c)| (off, len, ((c as f32) + 1.0).ln() - log_tot))
            .collect();
        let arena = &mut map.arena;
        entries.sort_unstable_by(|a, b| {
            let sa = &arena[a.0 as usize..a.0 as usize + a.1 as usize];
            let sb = &arena[b.0 as usize..b.0 as usize + b.1 as usize];
            sa.cmp(sb)
        });
        // Keep last value if duplicate keys existed in JSON.
        entries.dedup_by(|a, b| {
            let sa = &arena[a.0 as usize..a.0 as usize + a.1 as usize];
            let sb = &arena[b.0 as usize..b.0 as usize + b.1 as usize];
            if sa == sb {
                b.2 = a.2;
                true
            } else {
                false
            }
        });
        arena.shrink_to_fit();
        entries.shrink_to_fit();
        Self {
            arena: map.arena,
            entries,
        }
    }

    #[inline]
    fn get(&self, key: &str) -> Option<f32> {
        let kb = key.as_bytes();
        self.entries
            .binary_search_by(|&(off, len, _)| {
                self.arena[off as usize..off as usize + len as usize].cmp(kb)
            })
            .ok()
            .map(|i| self.entries[i].2)
    }
}

struct LowerTable {
    arena: Vec<u8>,
    entries: Vec<(u32, u16, u32)>,
}

impl LowerTable {
    fn from_flat(mut map: FlatCountMap, extra_bigrams: &FlatCountMap) -> Self {
        let mut arena = std::mem::take(&mut map.arena);
        let mut entries = std::mem::take(&mut map.entries);
        // Sort initial words_lower so we can binary-search for missing bigram endpoints.
        entries.sort_unstable_by(|a, b| {
            let sa = &arena[a.0 as usize..a.0 as usize + a.1 as usize];
            let sb = &arena[b.0 as usize..b.0 as usize + b.1 as usize];
            sa.cmp(sb)
        });
        entries.dedup_by(|a, b| {
            let sa = &arena[a.0 as usize..a.0 as usize + a.1 as usize];
            let sb = &arena[b.0 as usize..b.0 as usize + b.1 as usize];
            if sa == sb {
                b.2 = a.2;
                true
            } else {
                false
            }
        });
        // Ensure every bigram endpoint exists in `words_lower` (with count 0 if OOV)
        // so bigrams can be packed purely as `(prev_id, next_id) -> f32`.
        let initial_len = entries.len();
        let mut added = false;
        for &(off, len, _) in &extra_bigrams.entries {
            let s = &extra_bigrams.arena[off as usize..off as usize + len as usize];
            let Some(sp) = s.iter().position(|&b| b == b' ') else {
                continue;
            };
            for part in [&s[..sp], &s[sp + 1..]] {
                if part == b"<s>" {
                    continue;
                }
                let found = entries[..initial_len]
                    .binary_search_by(|&(o, l, _)| arena[o as usize..o as usize + l as usize].cmp(part))
                    .is_ok();
                if !found
                    && let (Ok(new_off), Ok(new_len)) =
                        (u32::try_from(arena.len()), u16::try_from(part.len()))
                {
                    arena.extend_from_slice(part);
                    entries.push((new_off, new_len, 0));
                    added = true;
                }
            }
        }
        if added {
            entries.sort_unstable_by(|a, b| {
                let sa = &arena[a.0 as usize..a.0 as usize + a.1 as usize];
                let sb = &arena[b.0 as usize..b.0 as usize + b.1 as usize];
                sa.cmp(sb)
            });
            entries.dedup_by(|a, b| {
                let sa = &arena[a.0 as usize..a.0 as usize + a.1 as usize];
                let sb = &arena[b.0 as usize..b.0 as usize + b.1 as usize];
                if sa == sb {
                    b.2 = b.2.max(a.2);
                    true
                } else {
                    false
                }
            });
        }
        arena.shrink_to_fit();
        entries.shrink_to_fit();
        Self { arena, entries }
    }

    #[inline]
    fn word_at(&self, idx: usize) -> &str {
        let (off, len, _) = self.entries[idx];
        // SAFETY: all slices inserted into `arena` originated from valid UTF-8 `String`s.
        unsafe { std::str::from_utf8_unchecked(&self.arena[off as usize..off as usize + len as usize]) }
    }

    #[inline]
    fn index_of(&self, key: &str) -> Option<u32> {
        let kb = key.as_bytes();
        self.entries
            .binary_search_by(|&(off, len, _)| {
                self.arena[off as usize..off as usize + len as usize].cmp(kb)
            })
            .ok()
            .map(|i| i as u32)
    }

    #[inline]
    fn get_count(&self, key: &str) -> u32 {
        self.index_of(key)
            .map_or(0, |i| self.entries[i as usize].2)
    }

    #[inline]
    fn get_key_count(&self, key: &str) -> Option<(&str, u32)> {
        self.index_of(key).map(|i| {
            let idx = i as usize;
            (self.word_at(idx), self.entries[idx].2)
        })
    }
}

struct Del1Index {
    hashes: Vec<u64>,
    wids: Vec<u32>,
}

impl Del1Index {
    fn build(lower: &LowerTable, lex_words: &[u32]) -> Self {
        let total_pairs: usize = lex_words
            .iter()
            .map(|&li| lower.entries[li as usize].1 as usize)
            .sum();
        let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(total_pairs);
        for (wid_idx, &li) in lex_words.iter().enumerate() {
            let wid = wid_idx as u32;
            let bytes = lower.word_at(li as usize).as_bytes();
            for i in 0..bytes.len() {
                pairs.push((fnv1a_64_without(bytes, i), wid));
            }
        }
        pairs.sort_unstable();
        let mut hashes = Vec::with_capacity(pairs.len());
        let mut wids = Vec::with_capacity(pairs.len());
        let mut i = 0;
        while i < pairs.len() {
            let h = pairs[i].0;
            let mut j = i + 1;
            while j < pairs.len() && pairs[j].0 == h {
                j += 1;
            }
            let mut kept = 0usize;
            let mut prev_wid = u32::MAX;
            for &(_, wid) in &pairs[i..j] {
                if wid == prev_wid {
                    continue;
                }
                prev_wid = wid;
                if kept < DEL1_BUCKET_CAP {
                    hashes.push(h);
                    wids.push(wid);
                    kept += 1;
                }
            }
            i = j;
        }
        hashes.shrink_to_fit();
        wids.shrink_to_fit();
        Self { hashes, wids }
    }

    #[inline]
    fn for_each_match<'a>(
        &self,
        del_key: &str,
        lower: &'a LowerTable,
        lex_words: &[u32],
        mut f: impl FnMut(&'a str),
    ) {
        let kb = del_key.as_bytes();
        let h = fnv1a_64(kb);
        let mut pos = self.hashes.partition_point(|&x| x < h);
        while pos < self.hashes.len() && self.hashes[pos] == h {
            let wid = self.wids[pos] as usize;
            let word = lower.word_at(lex_words[wid] as usize);
            if is_del1_of(kb, word.as_bytes()) {
                f(word);
            }
            pos += 1;
        }
    }
}

pub struct BigramLexiconLm {
    word_lp: WordLpTable,
    lower: LowerTable,
    bigram_lp: Vec<(u64, f32)>,
    char4: Vec<([u8; 4], u32)>,
    char3: Vec<([u8; 3], u32)>,
    log_tot: f32,
    /// Indices into `lower.entries` for corpus-attested lowercase words (count >= 3),
    /// sorted by descending frequency then lexicographically.
    lex_words: Vec<u32>,
    /// Lazy compact SymSpell 1-delete index built on first OOV candidate lookup.
    del1: std::sync::OnceLock<Del1Index>,
}

impl BigramLexiconLm {
    pub fn load_gz(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Cannot open LM {}: {e}", path.display()))?;
        let reader = BufReader::new(GzDecoder::new(file));
        let raw: LmStatsRaw =
            serde_json::from_reader(reader).map_err(|e| format!("Invalid LM {}: {e}", path.display()))?;
        Ok(Self::from_raw(raw))
    }

    fn from_raw(raw: LmStatsRaw) -> Self {
        let log_tot = ((raw.total_words.max(1) as f64) + 20000.0).ln() as f32;
        let word_lp = WordLpTable::from_flat(raw.words, log_tot);
        let lower = LowerTable::from_flat(raw.words_lower, &raw.bigrams);

        let mut bigram_lp: Vec<(u64, f32)> = Vec::with_capacity(raw.bigrams.entries.len());
        for &(off, len, c) in &raw.bigrams.entries {
            let bg = unsafe {
                std::str::from_utf8_unchecked(
                    &raw.bigrams.arena[off as usize..off as usize + len as usize],
                )
            };
            let Some((prev_w, next_w)) = bg.split_once(' ') else {
                continue;
            };
            let prev_id = if prev_w == "<s>" {
                BOS_ID
            } else {
                let Some(id) = lower.index_of(prev_w) else {
                    continue;
                };
                id
            };
            let next_id = if next_w == "<s>" {
                BOS_ID
            } else {
                let Some(id) = lower.index_of(next_w) else {
                    continue;
                };
                id
            };
            let prev_count = if prev_id == BOS_ID {
                0
            } else {
                lower.entries[prev_id as usize].2
            };
            let denom = (if prev_count > 0 { prev_count } else { 50 } as f32) + 100.0;
            let key = ((prev_id as u64) << 32) | (next_id as u64);
            bigram_lp.push((key, (((c as f32) + 0.5) / denom).ln()));
        }
        drop(raw.bigrams);
        bigram_lp.sort_unstable_by_key(|&(k, _)| k);
        bigram_lp.shrink_to_fit();

        let mut char4 = raw.char4.0;
        char4.sort_unstable_by_key(|&(k, _)| k);
        char4.shrink_to_fit();

        let mut char3 = raw.char3.0;
        char3.sort_unstable_by_key(|&(k, _)| k);
        char3.shrink_to_fit();

        let mut lex_words: Vec<u32> = lower
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, &(_, len, c))| {
                if c >= 3 && (2..=20).contains(&len) {
                    let w = lower.word_at(idx);
                    if w.bytes().all(|b| b.is_ascii_alphabetic() || b == b'\'') {
                        return Some(idx as u32);
                    }
                }
                None
            })
            .collect();
        lex_words.sort_unstable_by(|&a, &b| {
            let ca = lower.entries[a as usize].2;
            let cb = lower.entries[b as usize].2;
            cb.cmp(&ca)
                .then_with(|| lower.word_at(a as usize).cmp(lower.word_at(b as usize)))
        });
        lex_words.shrink_to_fit();

        Self {
            word_lp,
            lower,
            bigram_lp,
            char4,
            char3,
            log_tot,
            lex_words,
            del1: std::sync::OnceLock::new(),
        }
    }

    fn del1_index(&self) -> &Del1Index {
        self.del1
            .get_or_init(|| Del1Index::build(&self.lower, &self.lex_words))
    }

    #[inline]
    fn lookup_bigram(&self, prev_low: &str, next_low: &str) -> Option<f32> {
        let prev_id = if prev_low == "<s>" {
            BOS_ID
        } else {
            self.lower.index_of(prev_low)?
        };
        let next_id = if next_low == "<s>" {
            BOS_ID
        } else {
            self.lower.index_of(next_low)?
        };
        let key = ((prev_id as u64) << 32) | (next_id as u64);
        self.bigram_lp
            .binary_search_by_key(&key, |&(k, _)| k)
            .ok()
            .map(|i| self.bigram_lp[i].1)
    }

    fn strip_word_core(word: &str) -> Option<&str> {
        let trimmed = word.trim_matches(|c: char| !c.is_ascii_alphabetic());
        if trimmed.is_empty() {
            return None;
        }
        if trimmed
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'\'')
        {
            Some(trimmed)
        } else {
            None
        }
    }

    fn split_word_affixes(word: &str) -> Option<(&str, &str, &str)> {
        let bytes = word.as_bytes();
        let start = bytes.iter().position(|b| b.is_ascii_alphabetic())?;
        let end = bytes.iter().rposition(|b| b.is_ascii_alphabetic())? + 1;
        let core = &word[start..end];
        if !core
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'\'')
        {
            return None;
        }
        Some((&word[..start], core, &word[end..]))
    }

    fn lower_count(&self, w_low: &str) -> u32 {
        self.lower.get_count(w_low)
    }

    fn rescore_unigram(&self, w_low: &str, oov_pen: f32) -> f32 {
        let c = self.lower_count(w_low);
        if c == 0 {
            -oov_pen
        } else {
            let bonus = if c <= 2 { 10.3 } else { 11.2 };
            ((c as f32) + 1.0).ln() - self.log_tot + bonus
        }
    }

    fn rescore_bigram(&self, prev_low: &str, next_low: &str) -> f32 {
        self.lookup_bigram(prev_low, next_low)
            .map_or(0.0, |lp| (lp + 7.5).max(0.0))
    }

    /// Generate up to `max_cands` corpus-attested edit-distance 1–2 & visual-confusion candidates.
    fn generate_candidates<'a>(&'a self, w_low: &str, allow_ed2: bool, max_cands: usize) -> Vec<&'a str> {
        let del1 = self.del1_index();
        let mut seen: HashSet<&'a str> = HashSet::with_capacity(64);
        let insert_if_attested = |cand: &str, set: &mut HashSet<&'a str>| {
            if let Some((w, c)) = self.lower.get_key_count(cand)
                && c >= 3
            {
                set.insert(w);
            }
        };
        del1.for_each_match(w_low, &self.lower, &self.lex_words, |w| {
            seen.insert(w);
        });
        let bytes = w_low.as_bytes();
        let mut d1_buf = String::with_capacity(w_low.len());
        let mut d2_buf = String::with_capacity(w_low.len());
        let mut seen_d1: HashSet<String> = HashSet::new();

        for i in 0..bytes.len() {
            d1_buf.clear();
            d1_buf.push_str(&w_low[..i]);
            d1_buf.push_str(&w_low[i + 1..]);
            insert_if_attested(&d1_buf, &mut seen);
            del1.for_each_match(&d1_buf, &self.lower, &self.lex_words, |w| {
                seen.insert(w);
            });
            if allow_ed2 && bytes.len() >= 4 && seen_d1.insert(d1_buf.clone()) {
                let d1_len = d1_buf.len();
                for j in i..d1_len {
                    d2_buf.clear();
                    d2_buf.push_str(&d1_buf[..j]);
                    d2_buf.push_str(&d1_buf[j + 1..]);
                    insert_if_attested(&d2_buf, &mut seen);
                    del1.for_each_match(&d2_buf, &self.lower, &self.lex_words, |w| {
                        seen.insert(w);
                    });
                }
            }
        }

        if allow_ed2 && bytes.len() >= 3 {
            for &(from, to) in MULTI_CHAR_CONFUSIONS {
                let mut pos = 0usize;
                while let Some(rel) = w_low[pos..].find(from) {
                    let idx = pos + rel;
                    let mut alt = String::with_capacity(w_low.len() + 2);
                    alt.push_str(&w_low[..idx]);
                    alt.push_str(to);
                    alt.push_str(&w_low[idx + from.len()..]);
                    insert_if_attested(&alt, &mut seen);
                    del1.for_each_match(&alt, &self.lower, &self.lex_words, |w| {
                        seen.insert(w);
                    });
                    for k in 0..alt.len() {
                        d1_buf.clear();
                        d1_buf.push_str(&alt[..k]);
                        d1_buf.push_str(&alt[k + 1..]);
                        del1.for_each_match(&d1_buf, &self.lower, &self.lex_words, |w| {
                            seen.insert(w);
                        });
                    }
                    pos = idx + 1;
                }
            }
        }

        seen.remove(w_low);
        let mut out: Vec<(&str, u32)> = seen
            .into_iter()
            .filter(|c| c.len().abs_diff(w_low.len()) <= 2)
            .map(|c| (c, self.lower_count(c)))
            .collect();
        out.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        out.truncate(max_cands);
        out.into_iter().map(|(w, _)| w).collect()
    }

    pub fn score_word(&self, word: &str, prev_word: Option<&str>) -> f32 {
        let Some(core) = Self::strip_word_core(word) else {
            return 0.0;
        };
        let mut low_buf = [0u8; 64];
        let low_heap;
        let cl: &str = if core.len() <= low_buf.len() {
            for (dst, &b) in low_buf.iter_mut().zip(core.as_bytes()) {
                *dst = b.to_ascii_lowercase();
            }
            unsafe { std::str::from_utf8_unchecked(&low_buf[..core.len()]) }
        } else {
            low_heap = core.to_ascii_lowercase();
            &low_heap
        };
        let lower_c = self.lower.get_count(cl);
        let uni = if let Some(lp) = self.word_lp.get(core) {
            1.65 + 0.14 * (lp + 12.0)
        } else if lower_c > 0 {
            let lp = ((lower_c as f32) + 1.0).ln() - self.log_tot;
            1.25 + 0.12 * (lp + 12.0)
        } else if cl.len() <= 2 {
            -0.8
        } else {
            let mut pad_buf = [0u8; 66];
            let mut pad_heap = Vec::new();
            let bytes: &[u8] = if cl.len() + 2 <= pad_buf.len() {
                pad_buf[0] = b'^';
                pad_buf[1..1 + cl.len()].copy_from_slice(cl.as_bytes());
                pad_buf[1 + cl.len()] = b'$';
                &pad_buf[..cl.len() + 2]
            } else {
                pad_heap.reserve(cl.len() + 2);
                pad_heap.push(b'^');
                pad_heap.extend_from_slice(cl.as_bytes());
                pad_heap.push(b'$');
                &pad_heap
            };
            let ng = (bytes.len().saturating_sub(3)).max(1);
            let mut gs = 0.0_f32;
            for i in 0..bytes.len().saturating_sub(3) {
                let g4: [u8; 4] = [bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]];
                if let Ok(idx4) = self.char4.binary_search_by_key(&g4, |&(k, _)| k) {
                    let c4 = self.char4[idx4].1;
                    let g3: [u8; 3] = [g4[0], g4[1], g4[2]];
                    let c3 = self
                        .char3
                        .binary_search_by_key(&g3, |&(k, _)| k)
                        .ok()
                        .map_or(c4, |idx3| self.char3[idx3].1);
                    gs += ((c4 as f32 + 0.5) / (c3 as f32 + 5.0)).ln();
                } else {
                    gs += -4.5;
                }
            }
            ((gs / ng as f32) * 0.45).max(-2.2)
        };

        let mut prev_buf = [0u8; 64];
        let prev_heap;
        let prev_key: &str = match prev_word.and_then(Self::strip_word_core) {
            Some(s) if s.len() <= prev_buf.len() => {
                for (dst, &b) in prev_buf.iter_mut().zip(s.as_bytes()) {
                    *dst = b.to_ascii_lowercase();
                }
                unsafe { std::str::from_utf8_unchecked(&prev_buf[..s.len()]) }
            }
            Some(s) => {
                prev_heap = s.to_ascii_lowercase();
                &prev_heap
            }
            None => "<s>",
        };
        let bi = self
            .lookup_bigram(prev_key, cl)
            .map_or(0.0, |lp| ((lp + 7.5) * 0.28).max(0.0));
        uni + bi
    }
}

fn resample_stroke(pts: &[[f32; 2]], step: f32) -> Vec<[f32; 2]> {
    if pts.len() <= 1 {
        let p = pts.first().copied().unwrap_or([0.0, 0.0]);
        return vec![p, p, p];
    }
    let mut seg_lens = Vec::with_capacity(pts.len() - 1);
    let mut total = 0.0_f32;
    for i in 0..pts.len() - 1 {
        let l = (pts[i + 1][0] - pts[i][0]).hypot(pts[i + 1][1] - pts[i][1]);
        seg_lens.push(l);
        total += l;
    }
    if total < 1e-5 {
        return vec![pts[0], pts[0], pts[0]];
    }
    let num_out = ((total / step).ceil() as usize + 1).max(3);
    let mut cum_k = Vec::with_capacity(pts.len());
    let mut pts_k = Vec::with_capacity(pts.len());
    cum_k.push(0.0_f32);
    pts_k.push(pts[0]);
    let mut acc = 0.0_f32;
    for (i, &l) in seg_lens.iter().enumerate() {
        acc += l;
        if l > 1e-7 {
            cum_k.push(acc);
            pts_k.push(pts[i + 1]);
        }
    }
    if pts_k.len() < 2 {
        return vec![pts[0], pts[0], pts[0]];
    }
    let last_c = *cum_k.last().unwrap();
    let mut out = Vec::with_capacity(num_out);
    let mut j = 0usize;
    for i in 0..num_out {
        let target = if num_out == 1 {
            0.0
        } else {
            last_c * (i as f32) / ((num_out - 1) as f32)
        };
        while j + 1 < cum_k.len() - 1 && cum_k[j + 1] < target {
            j += 1;
        }
        let c0 = cum_k[j];
        let c1 = cum_k[j + 1];
        let alpha = if c1 > c0 { ((target - c0) / (c1 - c0)).clamp(0.0, 1.0) } else { 0.0 };
        out.push([
            pts_k[j][0] + alpha * (pts_k[j + 1][0] - pts_k[j][0]),
            pts_k[j][1] + alpha * (pts_k[j + 1][1] - pts_k[j][1]),
        ]);
    }
    out
}

fn reorder_delayed_strokes(strokes: Vec<Vec<[f32; 2]>>) -> Vec<Vec<[f32; 2]>> {
    if strokes.len() <= 1 {
        return strokes;
    }
    let mut out: Vec<(f32, f32, Vec<[f32; 2]>)> = Vec::with_capacity(strokes.len());
    for s in strokes {
        let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
        for &[x, _] in &s {
            x0 = x0.min(x);
            x1 = x1.max(x);
        }
        let mut insert_at = out.len();
        for i in (0..out.len()).rev() {
            let (prev_x0, prev_x1, _) = out[i];
            if x1 < prev_x0 {
                insert_at = i;
            } else if x0 > prev_x1 {
                break;
            }
        }
        out.insert(insert_at, (x0, x1, s));
    }
    out.into_iter().map(|(_, _, s)| s).collect()
}

/// Cluster a page or selection of strokes into top-to-bottom horizontal text lines.
///
/// Uses a two-pass scale-invariant algorithm:
/// 1. Tall/body strokes seed horizontal line bands (preventing high punctuation like
///    quotes `"`, apostrophes `'`, or `i`-dots from spawning spurious lines above text).
/// 2. Small marks attach to their nearest line band, preferring bands they horizontally overlap.
pub fn segment_lines(strokes: &[Vec<[f32; 2]>]) -> Vec<Vec<Vec<[f32; 2]>>> {
    let valid: Vec<Vec<[f32; 2]>> = strokes
        .iter()
        .map(|s| {
            s.iter()
                .copied()
                .filter(|p| p[0].is_finite() && p[1].is_finite())
                .collect::<Vec<_>>()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if valid.is_empty() {
        return Vec::new();
    }
    if valid.len() == 1 {
        return vec![valid];
    }

    struct StrokeInfo {
        yc: f32,
        y0: f32,
        y1: f32,
        core_y0: f32,
        core_y1: f32,
        x0: f32,
        x1: f32,
        idx: usize,
        pts: Vec<[f32; 2]>,
    }

    let infos: Vec<StrokeInfo> = valid
        .into_iter()
        .enumerate()
        .map(|(idx, pts)| {
            let (mut x0, mut y0, mut x1, mut y1) =
                (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
            let mut ys = Vec::with_capacity(pts.len());
            for &[x, y] in &pts {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                ys.push(y);
            }
            ys.sort_by(f32::total_cmp);
            // Use point-level vertical median and core body span so long cursive ascender /
            // descender loops (`f`, `g`, `y`, `l`) do not inflate line height or merge rows.
            let yc = if ys.len() >= 6 {
                percentile_sorted(&ys, 0.5)
            } else {
                0.5 * (y0 + y1)
            };
            let (core_y0, core_y1) = if ys.len() >= 10 {
                (percentile_sorted(&ys, 0.15), percentile_sorted(&ys, 0.85))
            } else {
                (y0, y1)
            };
            StrokeInfo {
                yc,
                y0,
                y1,
                core_y0,
                core_y1,
                x0,
                x1,
                idx,
                pts,
            }
        })
        .collect();

    let max_h = infos
        .iter()
        .map(|s| s.core_y1 - s.core_y0)
        .fold(0.0_f32, f32::max);
    let mut non_tiny: Vec<f32> = infos
        .iter()
        .map(|s| s.core_y1 - s.core_y0)
        .filter(|&h| h > (max_h * 0.15).max(1e-4))
        .collect();
    non_tiny.sort_by(f32::total_cmp);
    let med_h = if non_tiny.is_empty() {
        max_h.max(1e-3)
    } else {
        non_tiny[non_tiny.len() / 2].max(1e-3)
    };
    let merge_tol = med_h * 0.45;

    let mut body_strokes: Vec<StrokeInfo> = Vec::new();
    let mut small_strokes: Vec<StrokeInfo> = Vec::new();
    for s in infos {
        let h = s.core_y1 - s.core_y0;
        let full_h = s.y1 - s.y0;
        let w = s.x1 - s.x0;
        if h >= med_h * 0.55 || full_h >= med_h * 0.75 || w >= med_h * 1.2 {
            body_strokes.push(s);
        } else {
            small_strokes.push(s);
        }
    }
    if body_strokes.is_empty() {
        body_strokes = small_strokes;
        small_strokes = Vec::new();
    }
    body_strokes.sort_by(|a, b| a.yc.total_cmp(&b.yc));

    struct LineBand {
        y0: f32,
        y1: f32,
        core_y0: f32,
        core_y1: f32,
        x0: f32,
        x1: f32,
        yc_sum: f32,
        count: usize,
        items: Vec<(usize, Vec<[f32; 2]>)>,
    }

    // Pass 1: cluster body strokes top-to-bottom into line bands using core vertical spans.
    let mut lines: Vec<LineBand> = Vec::new();
    for s in body_strokes {
        let mut best_idx = None;
        let mut best_dist = f32::INFINITY;
        for (li, ln) in lines.iter().enumerate() {
            let overlap = s.core_y1.min(ln.core_y1) - s.core_y0.max(ln.core_y0);
            if overlap >= -merge_tol {
                let dist = (s.yc - ln.yc_sum / ln.count as f32).abs();
                let max_gap = ((ln.core_y1 - ln.core_y0) * 0.65).max(med_h * 0.85);
                if dist <= max_gap && dist < best_dist {
                    best_dist = dist;
                    best_idx = Some(li);
                }
            }
        }
        if let Some(li) = best_idx {
            let ln = &mut lines[li];
            ln.y0 = ln.y0.min(s.y0);
            ln.y1 = ln.y1.max(s.y1);
            ln.core_y0 = ln.core_y0.min(s.core_y0);
            ln.core_y1 = ln.core_y1.max(s.core_y1);
            ln.x0 = ln.x0.min(s.x0);
            ln.x1 = ln.x1.max(s.x1);
            ln.yc_sum += s.yc;
            ln.count += 1;
            ln.items.push((s.idx, s.pts));
        } else {
            lines.push(LineBand {
                y0: s.y0,
                y1: s.y1,
                core_y0: s.core_y0,
                core_y1: s.core_y1,
                x0: s.x0,
                x1: s.x1,
                yc_sum: s.yc,
                count: 1,
                items: vec![(s.idx, s.pts)],
            });
        }
    }

    // Pass 2: attach small marks (dots, quotes, apostrophes, commas, crossbars) to nearest line.
    for s in small_strokes {
        let mut best_idx = None;
        let mut best_score = f32::INFINITY;
        for (li, ln) in lines.iter().enumerate() {
            let v_gap = if s.y1 < ln.y0 {
                ln.y0 - s.y1
            } else if s.y0 > ln.y1 {
                s.y0 - ln.y1
            } else {
                0.0
            };
            let v_center = (s.yc - ln.yc_sum / ln.count as f32).abs();
            let h_gap = if s.x1 < ln.x0 {
                ln.x0 - s.x1
            } else if s.x0 > ln.x1 {
                s.x0 - ln.x1
            } else {
                0.0
            };
            let max_v_gap = ((ln.y1 - ln.y0) * 1.0).max(med_h * 1.8);
            if v_gap <= max_v_gap {
                let score = v_gap * 2.0 + v_center * 0.5 + h_gap * 0.15;
                if score < best_score {
                    best_score = score;
                    best_idx = Some(li);
                }
            }
        }
        if let Some(li) = best_idx {
            let ln = &mut lines[li];
            ln.x0 = ln.x0.min(s.x0);
            ln.x1 = ln.x1.max(s.x1);
            ln.items.push((s.idx, s.pts));
        } else {
            lines.push(LineBand {
                y0: s.y0,
                y1: s.y1,
                core_y0: s.core_y0,
                core_y1: s.core_y1,
                x0: s.x0,
                x1: s.x1,
                yc_sum: s.yc,
                count: 1,
                items: vec![(s.idx, s.pts)],
            });
        }
    }

    lines.sort_by(|a, b| (a.yc_sum / a.count as f32).total_cmp(&(b.yc_sum / b.count as f32)));
    lines
        .into_iter()
        .map(|mut ln| {
            ln.items.sort_by_key(|(idx, _)| *idx);
            let ordered = ln.items.into_iter().map(|(_, s)| s).collect();
            reorder_delayed_strokes(ordered)
        })
        .collect()
}

fn percentile_sorted(sorted: &[f32], q: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = q * (sorted.len() - 1) as f32;
    let lo = idx.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = idx - lo as f32;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

/// Split a very long / dense cursive line at natural horizontal word gaps so resampling stays
/// near the training step (`0.08`) and small cursive loops are never polygonalized away.
fn split_dense_line(strokes: &[Vec<[f32; 2]>]) -> Option<Vec<Vec<Vec<[f32; 2]>>>> {
    let valid: Vec<Vec<[f32; 2]>> = strokes
        .iter()
        .map(|s| {
            s.iter()
                .copied()
                .filter(|p| p[0].is_finite() && p[1].is_finite())
                .collect::<Vec<_>>()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if valid.len() < 2 {
        return None;
    }
    let ordered = reorder_delayed_strokes(valid);
    let mut ys: Vec<f32> = Vec::new();
    for s in &ordered {
        for &[_, y] in s {
            ys.push(y);
        }
    }
    if ys.is_empty() {
        return None;
    }
    let mean_y = ys.iter().sum::<f32>() / ys.len() as f32;
    let var_y = ys.iter().map(|&y| (y - mean_y) * (y - mean_y)).sum::<f32>() / ys.len() as f32;
    let std_y = var_y.sqrt();
    ys.sort_by(f32::total_cmp);
    let q05 = percentile_sorted(&ys, 0.05);
    let q95 = percentile_sorted(&ys, 0.95);
    let scale = (2.2 * std_y).max((q95 - q05) * 0.65).max(1e-3);

    let mut stroke_lens = Vec::with_capacity(ordered.len());
    let mut stroke_xs = Vec::with_capacity(ordered.len());
    let mut total_len = 0.0_f32;
    for s in &ordered {
        let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
        let mut len = 0.0_f32;
        for &[x, _] in s {
            x0 = x0.min(x);
            x1 = x1.max(x);
        }
        for pair in s.windows(2) {
            len += ((pair[1][0] - pair[0][0]) / scale).hypot((pair[1][1] - pair[0][1]) / scale);
        }
        total_len += len;
        stroke_lens.push(len);
        stroke_xs.push((x0, x1));
    }

    let budget = (MAX_POINTS as isize - 3 * ordered.len() as isize).max(64) as f32;
    if total_len / budget <= 0.105 {
        return None;
    }

    // Group strokes into non-overlapping horizontal clusters (preserving writing order)
    // and split at the widest horizontal word gap whenever a chunk would exceed ~75 norm units.
    let target_chunk_len = (budget * 0.088).min(68.0);
    let mut chunks: Vec<Vec<Vec<[f32; 2]>>> = Vec::new();
    let mut start = 0usize;
    while start < ordered.len() {
        let mut acc_len = 0.0_f32;
        let mut prefix_max_x = f32::NEG_INFINITY;
        let mut suffix_min_x = vec![f32::INFINITY; ordered.len() - start];
        let mut cur_min = f32::INFINITY;
        for i in (start..ordered.len()).rev() {
            cur_min = cur_min.min(stroke_xs[i].0);
            suffix_min_x[i - start] = cur_min;
        }
        let mut best_split: Option<(usize, f32)> = None;
        let mut reached_end = true;
        for i in start..ordered.len() {
            acc_len += stroke_lens[i];
            prefix_max_x = prefix_max_x.max(stroke_xs[i].1);
            if i + 1 < ordered.len() {
                let gap = (suffix_min_x[i + 1 - start] - prefix_max_x) / scale;
                if gap >= 0.22 && acc_len >= target_chunk_len * 0.35 {
                    let score = gap - ((acc_len - target_chunk_len * 0.78).abs() / target_chunk_len) * 0.5;
                    if best_split.is_none_or(|(_, best)| score > best) {
                        best_split = Some((i + 1, score));
                    }
                }
            }
            if acc_len >= target_chunk_len && best_split.is_some() {
                reached_end = false;
                break;
            }
        }
        if reached_end {
            chunks.push(ordered[start..].to_vec());
            break;
        }
        let split_at = best_split.unwrap().0;
        chunks.push(ordered[start..split_at].to_vec());
        start = split_at;
    }
    (chunks.len() > 1).then_some(chunks)
}

pub fn line_strokes_to_features(strokes: &[Vec<[f32; 2]>]) -> (Vec<f32>, usize, usize) {
    let valid: Vec<Vec<[f32; 2]>> = strokes
        .iter()
        .map(|s| {
            s.iter()
                .copied()
                .filter(|p| p[0].is_finite() && p[1].is_finite())
                .collect::<Vec<_>>()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if valid.is_empty() {
        return (vec![0.0; 4 * FEATURE_DIM], 4, 4);
    }
    let ordered = reorder_delayed_strokes(valid);
    let mut ys: Vec<f32> = Vec::new();
    let mut x_origin = f32::INFINITY;
    for s in &ordered {
        for &[x, y] in s {
            x_origin = x_origin.min(x);
            ys.push(y);
        }
    }
    let mean_y = ys.iter().sum::<f32>() / ys.len() as f32;
    let var_y = ys.iter().map(|&y| (y - mean_y) * (y - mean_y)).sum::<f32>() / ys.len() as f32;
    let std_y = var_y.sqrt();
    ys.sort_by(f32::total_cmp);
    let med_y = percentile_sorted(&ys, 0.5);
    let q05 = percentile_sorted(&ys, 0.05);
    let q95 = percentile_sorted(&ys, 0.95);
    let scale = (2.2 * std_y).max((q95 - q05) * 0.65).max(1e-3);

    let norm_strokes: Vec<Vec<[f32; 2]>> = ordered
        .iter()
        .map(|s| s.iter().map(|&[x, y]| [(x - x_origin) / scale, (y - med_y) / scale]).collect())
        .collect();

    let mut total_len = 0.0_f32;
    for s in &norm_strokes {
        for i in 0..s.len().saturating_sub(1) {
            total_len += (s[i + 1][0] - s[i][0]).hypot(s[i + 1][1] - s[i][1]);
        }
    }
    let budget = (MAX_POINTS as isize - 3 * norm_strokes.len() as isize).max(64) as f32;
    let base_step = 0.08_f32;
    let step = if total_len > 0.0 {
        base_step.max(total_len / budget)
    } else {
        base_step
    };
    let mut resampled: Vec<Vec<[f32; 2]>> = norm_strokes.iter().map(|s| resample_stroke(s, step)).collect();
    let mut total_pts: usize = resampled.iter().map(Vec::len).sum();
    if total_pts > MAX_POINTS {
        let step2 = step * (total_pts as f32 / (MAX_POINTS as f32 * 0.90));
        resampled = norm_strokes.iter().map(|s| resample_stroke(s, step2)).collect();
        total_pts = resampled.iter().map(Vec::len).sum();
    }

    let t_raw = total_pts.min(MAX_POINTS).max(4);
    let t_pad = ((t_raw + 3) / 4) * 4;
    let mut feats = vec![0.0_f32; t_pad * FEATURE_DIM];
    let mut pos = 0usize;
    let mut prev_xy: Option<[f32; 2]> = None;

    for s in &resampled {
        if pos >= MAX_POINTS {
            break;
        }
        let k = s.len().min(MAX_POINTS - pos);
        for i in 0..k {
            let row = &mut feats[(pos + i) * FEATURE_DIM..(pos + i + 1) * FEATURE_DIM];
            row[0] = s[i][1].clamp(-4.0, 4.0);
            if i == 0 {
                if let Some(prev) = prev_xy {
                    let jdx = s[0][0] - prev[0];
                    let jdy = s[0][1] - prev[1];
                    row[1] = jdx.clamp(-4.0, 4.0);
                    row[2] = jdy.clamp(-4.0, 4.0);
                    row[7] = jdx.hypot(jdy).ln_1p();
                }
                row[6] = 1.0;
            } else {
                let dx = (s[i][0] - s[i - 1][0]).clamp(-3.0, 3.0);
                let dy = (s[i][1] - s[i - 1][1]).clamp(-3.0, 3.0);
                let norm = dx.hypot(dy);
                let safe = norm.max(1e-5);
                row[1] = dx;
                row[2] = dy;
                row[3] = dx / safe;
                row[4] = dy / safe;
                row[7] = norm.ln_1p();
            }
            row[5] = if i + 1 == k { 0.0 } else { 1.0 };
        }
        prev_xy = Some(s[k - 1]);
        pos += k;
    }
    (feats, t_raw, t_pad)
}

#[inline(always)]
fn logsumexp2(a: f32, b: f32) -> f32 {
    if a == f32::NEG_INFINITY {
        return b;
    }
    if b == f32::NEG_INFINITY {
        return a;
    }
    if a > b {
        a + (b - a).exp().ln_1p()
    } else {
        b + (a - b).exp().ln_1p()
    }
}

fn extract_last_two_words(prefix: &str) -> (Option<&str>, &str) {
    let trimmed = prefix.trim_end();
    let mut parts = trimmed.rsplitn(3, ' ');
    let last = parts.next().unwrap_or("");
    let prev = parts.next();
    (prev, last)
}

fn ctc_beam_decode(
    logits: &[f32],
    t_len: usize,
    vocab: &[String],
    lm: Option<&BigramLexiconLm>,
    beam_width: usize,
    lm_weight: f32,
    temperature: f32,
) -> String {
    let v = vocab.len();
    if t_len == 0 || v == 0 {
        return String::new();
    }
    let space_id = vocab.iter().position(|s| s == " ");
    let mut beams: HashMap<String, (f32, f32, f32)> = HashMap::with_capacity(beam_width * 2);
    beams.insert(String::new(), (0.0, f32::NEG_INFINITY, 0.0));
    let mut lp_t = vec![0.0_f32; v];
    let mut top_idx: Vec<(usize, f32)> = Vec::with_capacity(v);

    let inv_temp = 1.0 / temperature;
    let mut next_beams: HashMap<String, (f32, f32, f32)> = HashMap::with_capacity(beam_width * 4);
    for t in 0..t_len {
        let row = &logits[t * v..(t + 1) * v];
        let mut max_v = f32::NEG_INFINITY;
        for &val in row {
            let scaled = val * inv_temp;
            if scaled > max_v {
                max_v = scaled;
            }
        }
        let mut sum_exp = 0.0_f32;
        for i in 0..v {
            sum_exp += (row[i] * inv_temp - max_v).exp();
        }
        let log_z = max_v + sum_exp.max(1e-12).ln();
        for i in 0..v {
            lp_t[i] = row[i] * inv_temp - log_z;
        }

        let p_blank_t = lp_t[0];
        if p_blank_t > -0.008 {
            for (_, (pb, pnb, _)) in beams.iter_mut() {
                *pb = logsumexp2(*pb, *pnb) + p_blank_t;
                *pnb = f32::NEG_INFINITY;
            }
            continue;
        }

        top_idx.clear();
        for cid in 1..v {
            if lp_t[cid] >= -9.5 {
                top_idx.push((cid, lp_t[cid]));
            }
        }
        top_idx.sort_by(|a, b| b.1.total_cmp(&a.1));
        top_idx.truncate(8);

        next_beams.clear();
        let acc_ref = |map: &mut HashMap<String, (f32, f32, f32)>, pref: &str, pb: f32, pnb: f32, lms: f32| {
            if let Some(cur) = map.get_mut(pref) {
                cur.0 = logsumexp2(cur.0, pb);
                cur.1 = logsumexp2(cur.1, pnb);
                if lms > cur.2 {
                    cur.2 = lms;
                }
            } else {
                map.insert(pref.to_owned(), (pb, pnb, lms));
            }
        };
        let acc_owned = |map: &mut HashMap<String, (f32, f32, f32)>, pref: String, pb: f32, pnb: f32, lms: f32| {
            map.entry(pref)
                .and_modify(|cur| {
                    cur.0 = logsumexp2(cur.0, pb);
                    cur.1 = logsumexp2(cur.1, pnb);
                    if lms > cur.2 {
                        cur.2 = lms;
                    }
                })
                .or_insert((pb, pnb, lms));
        };

        for (pref, &(pb, pnb, lms)) in &beams {
            let p_tot = logsumexp2(pb, pnb);
            acc_ref(&mut next_beams, pref, p_tot + p_blank_t, f32::NEG_INFINITY, lms);

            let last_ch = pref.chars().last();
            for &(cid, c_lp) in &top_idx {
                let ch_str = vocab[cid].as_str();
                let ch = ch_str.chars().next();
                if Some(cid) == space_id && (pref.is_empty() || last_ch == Some(' ')) {
                    continue;
                }
                if ch == last_ch && ch.is_some() {
                    acc_ref(&mut next_beams, pref, f32::NEG_INFINITY, pnb + c_lp, lms);
                    if pb > f32::NEG_INFINITY {
                        let mut np = String::with_capacity(pref.len() + ch_str.len());
                        np.push_str(pref);
                        np.push_str(ch_str);
                        acc_owned(&mut next_beams, np, f32::NEG_INFINITY, pb + c_lp, lms);
                    }
                } else {
                    let mut np = String::with_capacity(pref.len() + ch_str.len());
                    np.push_str(pref);
                    np.push_str(ch_str);
                    let mut new_lms = lms;
                    if let Some(lm) = lm
                        && Some(cid) == space_id
                        && !pref.is_empty()
                        && last_ch != Some(' ')
                    {
                        let (prev_w, last_w) = extract_last_two_words(pref);
                        new_lms = lms + lm_weight * lm.score_word(last_w, prev_w);
                    }
                    acc_owned(&mut next_beams, np, f32::NEG_INFINITY, p_tot + c_lp, new_lms);
                }
            }
        }

        let mut ranked: Vec<(String, (f32, f32, f32))> = next_beams.drain().collect();
        ranked.sort_by(|a, b| {
            let sa = logsumexp2(a.1.0, a.1.1) + a.1.2;
            let sb = logsumexp2(b.1.0, b.1.1) + b.1.2;
            sb.total_cmp(&sa)
        });
        ranked.truncate(beam_width);
        beams.clear();
        beams.extend(ranked);
    }

    let mut best_pref = String::new();
    let mut best_score = f32::NEG_INFINITY;
    for (pref, (pb, pnb, lms)) in beams {
        let mut score = logsumexp2(pb, pnb) + lms;
        if let Some(lm) = lm
            && !pref.is_empty()
            && !pref.ends_with(' ')
        {
            let (prev_w, last_w) = extract_last_two_words(&pref);
            score += lm_weight * lm.score_word(last_w, prev_w);
        }
        if score > best_score {
            best_score = score;
            best_pref = pref;
        }
    }
    best_pref.trim().to_string()
}

fn ascii_edit_distance(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut dp: Vec<usize> = (0..=bb.len()).collect();
    for (i, &ca) in ab.iter().enumerate() {
        let mut prev = dp[0];
        dp[0] = i + 1;
        for (j, &cb) in bb.iter().enumerate() {
            let tmp = dp[j + 1];
            let cost = usize::from(ca != cb);
            dp[j + 1] = (dp[j + 1] + 1).min(dp[j] + 1).min(prev + cost);
            prev = tmp;
        }
    }
    dp[bb.len()]
}

fn match_word_case(orig: &str, cand_low: &str) -> String {
    if orig.len() > 1 && orig.bytes().all(|b| !b.is_ascii_lowercase()) {
        return cand_low.to_ascii_uppercase();
    }
    if orig.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
        let mut out = String::with_capacity(cand_low.len());
        let mut chars = cand_low.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
        }
        return out;
    }
    cand_low.to_string()
}

/// Exact CTC forward log-probability `log P(token_ids | lp[t0..t1])`.
fn ctc_forward_score(lp: &[f32], v: usize, t0: usize, t1: usize, token_ids: &[usize]) -> f32 {
    if t1 <= t0 {
        return f32::NEG_INFINITY;
    }
    let l = token_ids.len();
    if l == 0 {
        let mut s = 0.0_f32;
        for t in t0..t1 {
            s += lp[t * v];
        }
        return s;
    }
    let s_len = 2 * l + 1;
    let mut ext = vec![0usize; s_len];
    for (i, &tid) in token_ids.iter().enumerate() {
        ext[2 * i + 1] = tid;
    }
    let mut alpha = vec![f32::NEG_INFINITY; s_len];
    let mut next = vec![f32::NEG_INFINITY; s_len];
    let row0 = &lp[t0 * v..(t0 + 1) * v];
    alpha[0] = row0[0];
    if s_len > 1 {
        alpha[1] = row0[ext[1]];
    }
    for t in (t0 + 1)..t1 {
        let row = &lp[t * v..(t + 1) * v];
        for s in 0..s_len {
            let mut acc = alpha[s];
            if s > 0 {
                acc = logsumexp2(acc, alpha[s - 1]);
            }
            if s > 1 && ext[s] != 0 && ext[s] != ext[s - 2] {
                acc = logsumexp2(acc, alpha[s - 2]);
            }
            next[s] = acc + row[ext[s]];
        }
        std::mem::swap(&mut alpha, &mut next);
    }
    logsumexp2(alpha[s_len - 1], alpha[s_len - 2])
}

/// Forced CTC Viterbi alignment mapping each whitespace-delimited token to `[t0, t1)`.
fn ctc_viterbi_word_spans(
    lp: &[f32],
    t_len: usize,
    v: usize,
    text: &str,
    char_to_id: &HashMap<char, usize>,
) -> Vec<(String, usize, usize)> {
    let chars: Vec<char> = text.chars().filter(|c| char_to_id.contains_key(c)).collect();
    if chars.is_empty() || t_len == 0 {
        return Vec::new();
    }
    let l = chars.len();
    let s_len = 2 * l + 1;
    let mut ext = vec![0usize; s_len];
    for (i, &ch) in chars.iter().enumerate() {
        ext[2 * i + 1] = char_to_id[&ch];
    }

    let mut dp = vec![f32::NEG_INFINITY; t_len * s_len];
    let mut bp = vec![0u32; t_len * s_len];
    dp[0] = lp[0];
    if s_len > 1 {
        dp[1] = lp[ext[1]];
    }
    for t in 1..t_len {
        let row = &lp[t * v..(t + 1) * v];
        let prev_off = (t - 1) * s_len;
        let cur_off = t * s_len;
        for s in 0..s_len {
            let mut best_v = dp[prev_off + s];
            let mut best_p = s;
            if s > 0 && dp[prev_off + s - 1] > best_v {
                best_v = dp[prev_off + s - 1];
                best_p = s - 1;
            }
            if s > 1 && ext[s] != 0 && ext[s] != ext[s - 2] && dp[prev_off + s - 2] > best_v {
                best_v = dp[prev_off + s - 2];
                best_p = s - 2;
            }
            dp[cur_off + s] = best_v + row[ext[s]];
            bp[cur_off + s] = best_p as u32;
        }
    }

    let last_off = (t_len - 1) * s_len;
    let best_end = dp[last_off + s_len - 1].max(dp[last_off + s_len - 2]);
    if !best_end.is_finite() {
        // Alignment is unreachable in t_len frames; let caller keep beam_text intact.
        return Vec::new();
    }
    let mut cur = if dp[last_off + s_len - 1] >= dp[last_off + s_len - 2] {
        s_len - 1
    } else {
        s_len - 2
    };
    let mut c_start = vec![t_len; l];
    let mut c_end = vec![0usize; l];
    let mut c_seen = vec![false; l];
    for t in (0..t_len).rev() {
        if cur % 2 == 1 {
            let ci = cur / 2;
            if t < c_start[ci] {
                c_start[ci] = t;
            }
            if !c_seen[ci] || t > c_end[ci] {
                c_end[ci] = t;
            }
            c_seen[ci] = true;
        }
        cur = bp[t * s_len + cur] as usize;
    }

    let mut words = Vec::new();
    let mut i = 0usize;
    while i < l {
        if chars[i] == ' ' {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < l && chars[j] != ' ' {
            j += 1;
        }
        let w: String = chars[i..j].iter().collect();
        let mut t0 = t_len;
        let mut t1 = 0usize;
        let mut any = false;
        for ci in i..j {
            if c_seen[ci] {
                t0 = t0.min(c_start[ci]);
                t1 = t1.max(c_end[ci] + 1);
                any = true;
            }
        }
        if any {
            let prev_end = if i > 0 && c_seen[i - 1] {
                c_end[i - 1] + 1
            } else {
                0
            };
            let next_start = if j < l && c_seen[j] {
                c_start[j]
            } else {
                t_len
            };
            t0 = t0.saturating_sub(2).max(prev_end);
            t1 = (t1 + 2).min(next_start);
            if t1 > t0 {
                words.push((w, t0, t1));
            }
        }
        i = j;
    }
    words
}

/// Acoustic-anchored OOV word rescorer using exact CTC forward log-probabilities.
/// Fixes 1–2 letter handwriting near-misses ("estaped"->"escaped", "assistece"->"assistance")
/// without overriding real names/acronyms whose strokes do not match dictionary candidates.
fn rescore_oov_words(
    logits: &[f32],
    t_len: usize,
    v: usize,
    beam_text: &str,
    lm: &BigramLexiconLm,
    char_to_id: &HashMap<char, usize>,
) -> String {
    if beam_text.is_empty() || t_len == 0 {
        return beam_text.to_string();
    }
    // Fast path: skip Viterbi + CTC forward completely if every alphabetic word is well-attested
    // and no adjacent pair forms a much stronger merged word.
    let raw_words: Vec<&str> = beam_text.split_whitespace().collect();
    let has_oov_or_rare = raw_words.iter().any(|w| {
        BigramLexiconLm::split_word_affixes(w).is_some_and(|(_, core, _)| {
            let len = core.len();
            let all_upper = core.bytes().all(|b| b.is_ascii_uppercase());
            len >= 3 && !(all_upper && len <= 5) && lm.lower_count(&core.to_ascii_lowercase()) <= 2
        })
    });
    let has_merge_pair = raw_words.windows(2).any(|pair| {
        if let (Some((_, a, sfx_a)), Some((pfx_b, b, _))) = (
            BigramLexiconLm::split_word_affixes(pair[0]),
            BigramLexiconLm::split_word_affixes(pair[1]),
        ) {
            if !sfx_a.is_empty() || !pfx_b.is_empty() || a.len() + b.len() < 4 {
                return false;
            }
            let al = a.to_ascii_lowercase();
            let bl = b.to_ascii_lowercase();
            let merged = format!("{al}{bl}");
            let mc = lm.lower_count(&merged);
            mc >= 80 && lm.lower_count(&al).min(lm.lower_count(&bl)) <= 10
        } else {
            false
        }
    });
    if !has_oov_or_rare && !has_merge_pair {
        return beam_text.to_string();
    }

    // Calibrated log-probabilities for CTC forward scoring (softens overconfident CTC spikes).
    let inv_temp = 1.0 / 1.80_f32;
    let mut lp = vec![0.0_f32; t_len * v];
    for t in 0..t_len {
        let src = &logits[t * v..(t + 1) * v];
        let dst = &mut lp[t * v..(t + 1) * v];
        let mut max_v = f32::NEG_INFINITY;
        for &val in src {
            let s = val * inv_temp;
            if s > max_v {
                max_v = s;
            }
        }
        let mut sum_e = 0.0_f32;
        for i in 0..v {
            sum_e += (src[i] * inv_temp - max_v).exp();
        }
        let log_z = max_v + sum_e.max(1e-12).ln();
        for i in 0..v {
            dst[i] = src[i] * inv_temp - log_z;
        }
    }

    let spans = ctc_viterbi_word_spans(&lp, t_len, v, beam_text, char_to_id);
    if spans.is_empty() {
        return beam_text.to_string();
    }

    let mut out_words: Vec<String> = spans.iter().map(|(w, _, _)| w.clone()).collect();
    let alpha_uni = 1.20_f32;
    let alpha_bi = 0.75_f32;
    let oov_pen = 3.00_f32;
    let mut orig_ids = Vec::with_capacity(32);
    let mut cand_ids = Vec::with_capacity(32);

    for (idx, (w, t0, t1)) in spans.iter().enumerate() {
        let Some((pfx, core, sfx)) = BigramLexiconLm::split_word_affixes(w) else {
            continue;
        };
        if core.len() < 3 {
            continue;
        }
        if core.bytes().all(|b| b.is_ascii_uppercase()) && core.len() <= 5 {
            continue;
        }
        let w_low = core.to_ascii_lowercase();
        let orig_count = lm.lower_count(&w_low);
        if orig_count > 2 {
            continue;
        }
        let is_rare_in_dict = orig_count > 0;
        let mid_sentence_proper =
            idx > 0 && core.as_bytes()[0].is_ascii_uppercase() && core.bytes().skip(1).any(|b| b.is_ascii_lowercase());
        if is_rare_in_dict && mid_sentence_proper {
            continue;
        }

        let prev_low = if idx > 0 {
            BigramLexiconLm::strip_word_core(&out_words[idx - 1])
                .map(str::to_ascii_lowercase)
                .unwrap_or_else(|| "<s>".to_string())
        } else {
            "<s>".to_string()
        };
        let next_low = if idx + 1 < spans.len() {
            BigramLexiconLm::strip_word_core(&spans[idx + 1].0)
                .map(str::to_ascii_lowercase)
                .unwrap_or_else(|| "</s>".to_string())
        } else {
            "</s>".to_string()
        };

        orig_ids.clear();
        for ch in w.chars() {
            if let Some(&cid) = char_to_id.get(&ch) {
                orig_ids.push(cid);
            }
        }
        let orig_ctc = ctc_forward_score(&lp, v, *t0, *t1, &orig_ids);
        let orig_score = orig_ctc
            + alpha_uni * lm.rescore_unigram(&w_low, oov_pen)
            + alpha_bi * (lm.rescore_bigram(&prev_low, &w_low) + lm.rescore_bigram(&w_low, &next_low));

        let cands = lm.generate_candidates(&w_low, !mid_sentence_proper && !is_rare_in_dict, 64);
        let mut best_w = w.clone();
        let mut best_score = orig_score
            + if is_rare_in_dict {
                1.45
            } else if mid_sentence_proper {
                0.90
            } else {
                0.45
            };

        for cand_low in cands {
            let d = ascii_edit_distance(&w_low, cand_low);
            if d == 0 || d > 2 {
                continue;
            }
            if (mid_sentence_proper || is_rare_in_dict) && d > 1 {
                continue;
            }
            if is_rare_in_dict && lm.lower_count(cand_low) < 80 {
                continue;
            }
            let cand_core = match_word_case(core, cand_low);
            let mut cand_full = String::with_capacity(pfx.len() + cand_core.len() + sfx.len());
            cand_full.push_str(pfx);
            cand_full.push_str(&cand_core);
            cand_full.push_str(sfx);

            cand_ids.clear();
            let mut ok = true;
            for ch in cand_full.chars() {
                if let Some(&cid) = char_to_id.get(&ch) {
                    cand_ids.push(cid);
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }

            let ctc_s = ctc_forward_score(&lp, v, *t0, *t1, &cand_ids);
            let max_drop = if is_rare_in_dict {
                4.0
            } else if mid_sentence_proper {
                4.2
            } else if d == 1 {
                6.8
            } else {
                5.2
            };
            if orig_ctc - ctc_s > max_drop {
                continue;
            }
            let ed_pen = if d == 2 { 1.35 } else { 0.0 };
            let sc = ctc_s
                + alpha_uni * lm.rescore_unigram(cand_low, oov_pen)
                + alpha_bi * (lm.rescore_bigram(&prev_low, cand_low) + lm.rescore_bigram(cand_low, &next_low))
                - ed_pen;
            if sc > best_score {
                best_score = sc;
                best_w = cand_full;
            }
        }

        // Also test splitting merged OOV cursive words (e.g. "inthe" -> "in the") into two
        // common attested words when acoustics support a space between them.
        if !is_rare_in_dict && !mid_sentence_proper && w_low.len() >= 4 {
            for split in 1..w_low.len() {
                let left = &w_low[..split];
                let right = &w_low[split..];
                let left_c = lm.lower_count(left);
                let right_c = lm.lower_count(right);
                let min_left = if left.len() == 1 { 2000 } else { 80 };
                let min_right = if right.len() == 1 { 2000 } else { 80 };
                if left_c < min_left || right_c < min_right {
                    continue;
                }
                let left_cased = match_word_case(&core[..split], left);
                let right_cased = right;
                let cand_full = format!("{pfx}{left_cased} {right_cased}{sfx}");
                cand_ids.clear();
                let mut ok = true;
                for ch in cand_full.chars() {
                    if let Some(&cid) = char_to_id.get(&ch) {
                        cand_ids.push(cid);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
                let ctc_s = ctc_forward_score(&lp, v, *t0, *t1, &cand_ids);
                if orig_ctc - ctc_s > 4.5 {
                    continue;
                }
                let sc = ctc_s
                    + alpha_uni * (0.5 * (lm.rescore_unigram(left, oov_pen) + lm.rescore_unigram(right, oov_pen)))
                    + alpha_bi
                        * (lm.rescore_bigram(&prev_low, left)
                            + lm.rescore_bigram(left, right)
                            + lm.rescore_bigram(right, &next_low))
                    - 0.85;
                if sc > best_score {
                    best_score = sc;
                    best_w = cand_full;
                }
            }
        }

        out_words[idx] = best_w;
    }

    // Second pass: repair spurious cursive mid-word spaces (e.g. "entering hum an" -> "entering human")
    // when concatenating two adjacent tokens yields a strongly attested single word supported by acoustics.
    let mut merged_out: Vec<String> = Vec::with_capacity(out_words.len());
    let mut i = 0usize;
    while i < out_words.len() {
        if i + 1 < out_words.len()
            && !out_words[i].contains(' ')
            && !out_words[i + 1].contains(' ')
            && let (Some((pfx_a, a, sfx_a)), Some((pfx_b, b, sfx_b))) = (
                BigramLexiconLm::split_word_affixes(&out_words[i]),
                BigramLexiconLm::split_word_affixes(&out_words[i + 1]),
            )
            && sfx_a.is_empty()
            && pfx_b.is_empty()
            && a.len() + b.len() >= 4
        {
            let al = a.to_ascii_lowercase();
            let bl = b.to_ascii_lowercase();
            let merged_low = format!("{al}{bl}");
            let mc = lm.lower_count(&merged_low);
            let min_part = lm.lower_count(&al).min(lm.lower_count(&bl));
            if mc >= 80 && min_part <= 10 && lm.rescore_bigram(&al, &bl) == 0.0 {
                let t0 = spans[i].1;
                let t1 = spans[i + 1].2;
                let pair_str = format!("{} {}", out_words[i], out_words[i + 1]);
                let merged_core = match_word_case(a, &merged_low);
                let merged_str = format!("{pfx_a}{merged_core}{sfx_b}");
                orig_ids.clear();
                cand_ids.clear();
                let mut ok = true;
                for ch in pair_str.chars() {
                    if let Some(&cid) = char_to_id.get(&ch) {
                        orig_ids.push(cid);
                    } else {
                        ok = false;
                        break;
                    }
                }
                for ch in merged_str.chars() {
                    if let Some(&cid) = char_to_id.get(&ch) {
                        cand_ids.push(cid);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok && t1 > t0 {
                    let prev_low = merged_out
                        .last()
                        .and_then(|w| BigramLexiconLm::strip_word_core(w))
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_else(|| "<s>".to_string());
                    let next_low = if i + 2 < out_words.len() {
                        BigramLexiconLm::strip_word_core(&out_words[i + 2])
                            .map(str::to_ascii_lowercase)
                            .unwrap_or_else(|| "</s>".to_string())
                    } else {
                        "</s>".to_string()
                    };
                    let pair_ctc = ctc_forward_score(&lp, v, t0, t1, &orig_ids);
                    let merged_ctc = ctc_forward_score(&lp, v, t0, t1, &cand_ids);
                    let pair_sc = pair_ctc
                        + alpha_uni * 0.5 * (lm.rescore_unigram(&al, oov_pen) + lm.rescore_unigram(&bl, oov_pen))
                        + alpha_bi * (lm.rescore_bigram(&prev_low, &al) + lm.rescore_bigram(&bl, &next_low));
                    let merged_sc = merged_ctc
                        + alpha_uni * lm.rescore_unigram(&merged_low, oov_pen)
                        + alpha_bi * (lm.rescore_bigram(&prev_low, &merged_low) + lm.rescore_bigram(&merged_low, &next_low));
                    if pair_ctc - merged_ctc <= 3.5 && merged_sc > pair_sc + 0.90 {
                        merged_out.push(merged_str);
                        i += 2;
                        continue;
                    }
                }
            }
        }
        merged_out.push(out_words[i].clone());
        i += 1;
    }
    merged_out.join(" ")
}

pub struct HtrModel {
    frec: FrecFile,
    rope: RopeTable,
    lm: Option<BigramLexiconLm>,
    char_to_id: HashMap<char, usize>,
}

impl HtrModel {
    pub fn load(frec: FrecFile, lm: Option<BigramLexiconLm>) -> Result<Self, String> {
        if frec.header.kind != "htr_conformer_v2" {
            return Err(format!("Expected htr_conformer_v2 model, got {}", frec.header.kind));
        }
        let d = frec.header.config.d_model;
        let nhead = frec.header.config.nhead;
        if nhead == 0 || d == 0 || d % nhead != 0 {
            return Err(format!("Invalid HTR model dimensions: d_model={d}, nhead={nhead}"));
        }
        let hd = d / nhead;
        let rope = RopeTable::new(hd, 512);
        let mut char_to_id = HashMap::with_capacity(frec.header.vocab.len());
        for (idx, s) in frec.header.vocab.iter().enumerate() {
            if idx > 0 {
                let mut chars = s.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    char_to_id.insert(c, idx);
                }
            }
        }
        Ok(Self {
            frec,
            rope,
            lm,
            char_to_id,
        })
    }

    pub fn recognize_line(&self, strokes: &[Vec<[f32; 2]>]) -> Result<String, String> {
        if let Some(chunks) = split_dense_line(strokes) {
            let mut parts = Vec::with_capacity(chunks.len());
            for chunk in &chunks {
                let part = self.recognize_single_chunk(chunk)?;
                if !part.is_empty() {
                    parts.push(part);
                }
            }
            return Ok(parts.join(" "));
        }
        self.recognize_single_chunk(strokes)
    }

    fn recognize_single_chunk(&self, strokes: &[Vec<[f32; 2]>]) -> Result<String, String> {
        let cfg = &self.frec.header.config;
        let d = cfg.d_model;
        let nhead = cfg.nhead;
        let dim_ff = cfg.dim_ff;
        let vocab = &self.frec.header.vocab;

        let (feats, t_raw, t_pad) = line_strokes_to_features(strokes);
        let (w0, _) = self.frec.f32_slice("stem.0.weight")?;
        let (b0, _) = self.frec.f32_slice("stem.0.bias")?;
        let (h0, t1) = conv1d(&feats, t_pad, cfg.in_features, w0, b0, d / 2, 5, 2, 2, true);
        let (w2, _) = self.frec.f32_slice("stem.2.weight")?;
        let (b2, _) = self.frec.f32_slice("stem.2.bias")?;
        let (h1, t_enc) = conv1d(&h0, t1, d / 2, w2, b2, d, 5, 2, 2, true);

        let mut x = vec![0.0_f32; t_enc * d];
        let (in_w, _) = self.frec.f32_slice("in_norm.weight")?;
        let (in_b, _) = self.frec.f32_slice("in_norm.bias")?;
        layer_norm(&h1, t_enc, d, in_w, in_b, &mut x);

        for l in 0..cfg.num_layers {
            conformer_block(
                &self.frec,
                &format!("layers.{l}"),
                true,
                &mut x,
                t_enc,
                d,
                nhead,
                dim_ff,
                cfg.conv_kernel,
                &self.rope,
            )?;
        }

        let head_w = self.frec.linear("ctc_head.weight")?;
        let head_b = self.frec.opt_f32("ctc_head.bias");
        let mut logits = vec![0.0_f32; t_enc * vocab.len()];
        linear(&x, t_enc, &head_w, head_b, &mut logits);

        let valid_out = ((t_raw + 3) / 4).min(t_enc);
        let beam = ctc_beam_decode(
            &logits,
            valid_out,
            vocab,
            self.lm.as_ref(),
            32,
            0.70,
            1.25,
        );
        if let Some(lm) = self.lm.as_ref() {
            Ok(rescore_oov_words(
                &logits,
                valid_out,
                vocab.len(),
                &beam,
                lm,
                &self.char_to_id,
            ))
        } else {
            Ok(beam)
        }
    }

    pub fn recognize_strokes(&self, strokes: &[Vec<[f32; 2]>]) -> Result<String, String> {
        let lines = segment_lines(strokes);
        if lines.is_empty() {
            return Ok(String::new());
        }
        let mut out = Vec::with_capacity(lines.len());
        for line in &lines {
            let text = self.recognize_line(line)?;
            if !text.is_empty() {
                out.push(text);
            }
        }
        Ok(out.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lm() -> BigramLexiconLm {
        let flat = |pairs: &[(&str, u32)]| -> FlatCountMap {
            let mut out = FlatCountMap::default();
            for &(w, c) in pairs {
                let off = out.arena.len() as u32;
                out.arena.extend_from_slice(w.as_bytes());
                out.entries.push((off, w.len() as u16, c));
            }
            out
        };
        let word_pairs = [
            ("the", 50_000u32),
            ("in", 25_000),
            ("and", 30_000),
            ("ard", 2), // obscure /usr/share/dict/words entry with count == 2
            ("escaped", 800),
            ("assistance", 600),
            ("extend", 500),
            ("prisoner", 400),
            ("quickly", 700),
            ("famous", 900),
        ];
        BigramLexiconLm::from_raw(LmStatsRaw {
            total_words: 500_000,
            words: flat(&word_pairs),
            words_lower: flat(&word_pairs),
            bigrams: flat(&[("the prisoner", 120), ("prisoner escaped", 80)]),
            char4: FixedNgramMap::default(),
            char3: FixedNgramMap::default(),
        })
    }

    #[test]
    fn rescorer_fixes_near_miss_when_acoustics_support_candidate_and_preserves_true_oov() {
        let lm = test_lm();
        let mut vocab = vec!["<blank>".to_string(), " ".to_string()];
        for ch in 'a'..='z' {
            vocab.push(ch.to_string());
        }
        let mut char_to_id = HashMap::new();
        for (i, s) in vocab.iter().enumerate().skip(1) {
            char_to_id.insert(s.chars().next().unwrap(), i);
        }
        let v = vocab.len();

        // Synthesize CTC logits for "estaped" where the 't' frame also has strong 'c' logit (near-miss).
        let text = "estaped";
        let t_len = text.len() * 2 + 1;
        let mut logits = vec![-6.0_f32; t_len * v];
        for (ci, ch) in text.chars().enumerate() {
            let blank_t = ci * 2;
            logits[blank_t * v] = 5.0;
            let char_t = ci * 2 + 1;
            let cid = char_to_id[&ch];
            logits[char_t * v + cid] = 5.0;
            if ch == 't' {
                logits[char_t * v + char_to_id[&'c']] = 4.1;
            }
        }
        logits[(t_len - 1) * v] = 5.0;

        let fixed = rescore_oov_words(&logits, t_len, v, "estaped", &lm, &char_to_id);
        assert_eq!(fixed, "escaped", "expected near-miss OOV word to snap to acoustically supported 'escaped'");

        // Now synthesize sharp unambiguous logits for a genuine unknown name "zxqvkj" -> must NOT be corrupted.
        let oov = "zxqvkj";
        let t2 = oov.len() * 2 + 1;
        let mut logits2 = vec![-12.0_f32; t2 * v];
        for (ci, ch) in oov.chars().enumerate() {
            logits2[(ci * 2) * v] = 8.0;
            logits2[(ci * 2 + 1) * v + char_to_id[&ch]] = 8.0;
        }
        logits2[(t2 - 1) * v] = 8.0;
        let kept = rescore_oov_words(&logits2, t2, v, oov, &lm, &char_to_id);
        assert_eq!(kept, oov, "genuine OOV token must stay untouched");

        // Rare dictionary entry (`count == 2`, like `/usr/share/dict/words` "ard") with strong
        // acoustic support for common "and" should snap to "and".
        let rare = "ard";
        let t3 = rare.len() * 2 + 1;
        let mut logits3 = vec![-6.0_f32; t3 * v];
        for (ci, ch) in rare.chars().enumerate() {
            logits3[(ci * 2) * v] = 5.0;
            logits3[(ci * 2 + 1) * v + char_to_id[&ch]] = 5.0;
            if ch == 'r' {
                logits3[(ci * 2 + 1) * v + char_to_id[&'n']] = 4.3;
            }
        }
        logits3[(t3 - 1) * v] = 5.0;
        let fixed_rare = rescore_oov_words(&logits3, t3, v, rare, &lm, &char_to_id);
        assert_eq!(fixed_rare, "and", "rare count<=2 cursive slip should snap to common 'and'");

        // Merged cursive OOV word "inthe" with space logit between 'n' and 't' splits to "in the".
        let merged = "inthe";
        let t4 = merged.len() * 2 + 2;
        let mut logits4 = vec![-6.0_f32; t4 * v];
        for (ci, ch) in merged.chars().enumerate() {
            let slot = if ci >= 2 { ci * 2 + 2 } else { ci * 2 + 1 };
            logits4[(slot - 1) * v] = 5.0;
            logits4[slot * v + char_to_id[&ch]] = 5.0;
        }
        logits4[4 * v + char_to_id[&' ']] = 4.0;
        logits4[4 * v] = 4.5;
        logits4[(t4 - 1) * v] = 5.0;
        let split = rescore_oov_words(&logits4, t4, v, merged, &lm, &char_to_id);
        assert_eq!(split, "in the", "merged OOV 'inthe' with space acoustics should split to 'in the'");
    }

    #[test]
    fn cursive_line_segmentation_and_dense_line_chunking() {
        // Two adjacent cursive lines whose tall ascender/descender loops approach each other
        // must remain two distinct lines via core vertical spans.
        let mut line1 = Vec::new();
        for i in 0..16 {
            let x = 20.0 + i as f32 * 8.0;
            let y = if i == 6 { 76.0 } else { 42.0 + (i % 2) as f32 * 6.0 }; // deep 'g' descender
            line1.push([x, y]);
        }
        let mut line2 = Vec::new();
        for i in 0..16 {
            let x = 20.0 + i as f32 * 8.0;
            let y = if i == 6 { 64.0 } else { 98.0 + (i % 2) as f32 * 6.0 }; // tall 'h' ascender
            line2.push([x, y]);
        }
        let lines = segment_lines(&[line1, line2]);
        assert_eq!(lines.len(), 2, "adjacent cursive lines with touching ascender/descender loops must stay separate");

        // A very long dense cursive line (exceeding MAX_POINTS at step 0.08) splits cleanly at word gaps.
        let mut dense = Vec::new();
        for word in 0..12 {
            let base_x = word as f32 * 140.0;
            let mut stroke = Vec::new();
            for i in 0..40 {
                let x = base_x + i as f32 * 2.5;
                let y = 50.0 + (i as f32 * 0.9).sin() * 14.0;
                stroke.push([x, y]);
            }
            dense.push(stroke);
        }
        let chunks = split_dense_line(&dense).expect("long dense cursive line should chunk at word gaps");
        assert!(chunks.len() >= 2);
        let total_strokes: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total_strokes, dense.len());
    }
}
