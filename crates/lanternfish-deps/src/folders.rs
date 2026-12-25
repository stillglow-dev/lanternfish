//! Folders of a repository in an order in which all that lies below one
//! follows it at once. So the folders above one are found by going from each
//! to the next, and those below one are a range of numbers: no path is
//! looked up once for each folder above it.

use std::cmp::Ordering;

/// Whether `path` is `folder` or lies below it; `""` is above all.
pub(crate) fn is_in(folder: &str, path: &str) -> bool {
    match path.strip_prefix(folder) {
        Some(rest) => folder.is_empty() || rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

/// The path of `path` as seen from `folder`, in which it is.
pub(crate) fn from_folder<'p>(folder: &str, path: &'p str) -> &'p str {
    let rest = path.get(folder.len()..).unwrap_or("");
    rest.strip_prefix('/').unwrap_or(rest)
}

/// The order: a path, then all below it, then the next.
fn order(a: &str, b: &str) -> Ordering {
    crate::work::step(a.len().min(b.len()));
    let differs = a.bytes().zip(b.bytes()).find(|(x, y)| x != y);
    match differs {
        None => a.len().cmp(&b.len()),
        Some((b'/', _)) => Ordering::Less,
        Some((_, b'/')) => Ordering::Greater,
        Some((x, y)) => x.cmp(&y),
    }
}

/// The folders, each known by its place in the order.
#[derive(Debug)]
pub(crate) struct Folders<'p> {
    paths: Vec<&'p str>,
    /// The nearest folder above each that is one of them.
    above: Vec<Option<usize>>,
    /// Where the folders below each end.
    end: Vec<usize>,
}

impl<'p> Folders<'p> {
    pub(crate) fn new(paths: impl IntoIterator<Item = &'p str>) -> Self {
        let mut paths: Vec<&str> = paths.into_iter().collect();
        paths.sort_unstable_by(|a, b| order(a, b));
        paths.dedup();
        let mut above = Vec::with_capacity(paths.len());
        let mut end = vec![paths.len(); paths.len()];
        let mut open: Vec<usize> = Vec::new();
        for (at, path) in paths.iter().enumerate() {
            while let Some(&last) = open.last() {
                if is_in(paths[last], path) {
                    break;
                }
                end[last] = at;
                open.pop();
            }
            above.push(open.last().copied());
            open.push(at);
        }
        Folders { paths, above, end }
    }

    pub(crate) fn len(&self) -> usize {
        self.paths.len()
    }

    pub(crate) fn path(&self, at: usize) -> &'p str {
        self.paths[at]
    }

    /// The place of a folder, if it is one of them.
    pub(crate) fn find(&self, path: &str) -> Option<usize> {
        self.paths.binary_search_by(|p| order(p, path)).ok()
    }

    /// The nearest one above.
    pub(crate) fn above(&self, at: usize) -> Option<usize> {
        self.above[at]
    }

    /// Those below, without the folder itself.
    pub(crate) fn below(&self, at: usize) -> std::ops::Range<usize> {
        at + 1..self.end[at]
    }
}

/// Paths of which none lies in another one, in order: the starts of paths.
/// Of two that would, only the shorter one counts.
#[derive(Debug, Default)]
pub(crate) struct Starts(Vec<String>);

impl Starts {
    pub(crate) fn new(paths: impl IntoIterator<Item = String>) -> Self {
        let mut all: Vec<String> = paths.into_iter().collect();
        all.sort_unstable_by(|a, b| order(a, b));
        all.dedup_by(|next, kept| is_in(kept, next));
        Starts(all)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether one of them is the start of this path.
    pub(crate) fn has_start_of(&self, path: &str) -> bool {
        // As none lies in another one, only the last one before the path
        // can be its start.
        let after = self.0.partition_point(|s| order(s, path).is_le());
        after > 0 && is_in(&self.0[after - 1], path)
    }

    /// The folders, `top` and those below it, in which `file` is a path with
    /// one of these starts, all as seen from `top`.
    pub(crate) fn spans(&self, folders: &Folders<'_>, top: usize, file: &str) -> Spans {
        let base = folders.path(top);
        let below = folders.below(top);
        let first = |from: usize, is_before: &dyn Fn(&str) -> bool| {
            let rest = &folders.paths[from..below.end];
            from + rest.partition_point(|p| is_before(from_folder(base, p)))
        };
        let mut spans = Vec::new();
        for start in &self.0 {
            if start.is_empty() {
                spans.push((top, below.end));
                continue;
            }
            let from = first(below.start, &|p| order(p, start).is_lt());
            let to = first(from, &|p| is_in(start, p));
            spans.push((from, to));
            // The file itself.
            if start == file {
                spans.push((top, top + 1));
            } else if let Some(folder) = start.strip_suffix(file).and_then(|s| s.strip_suffix('/'))
            {
                let at = first(below.start, &|p| order(p, folder).is_lt());
                if at < below.end && from_folder(base, folders.paths[at]) == folder {
                    spans.push((at, at + 1));
                }
            }
        }
        spans.retain(|(from, to)| from < to);
        spans.sort_unstable();
        Spans(spans)
    }
}

/// Ranges of folders. No two have a folder in common.
#[derive(Debug, Default)]
pub(crate) struct Spans(Vec<(usize, usize)>);

impl Spans {
    pub(crate) fn has(&self, at: usize) -> bool {
        let after = self.0.partition_point(|(from, _)| *from <= at);
        after > 0 && at < self.0[after - 1].1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All paths of up to three folders, some of whose names sort around `/`.
    fn paths() -> Vec<String> {
        let names = ["a", "a-b", "a.b", "a0", "Cargo.toml"];
        let mut out = vec![String::new()];
        for x in names {
            out.push(x.to_string());
            for y in names {
                out.push(format!("{x}/{y}"));
                out.extend(names.map(|z| format!("{x}/{y}/{z}")));
            }
        }
        out
    }

    #[test]
    fn what_lies_below_a_folder_follows_it() {
        let paths = paths();
        let all = Folders::new(paths.iter().map(String::as_str));
        assert_eq!(all.len(), paths.len());
        for at in 0..all.len() {
            assert_eq!(all.find(all.path(at)), Some(at));
            let above = (0..all.len())
                .filter(|&o| o != at && is_in(all.path(o), all.path(at)))
                .max_by_key(|&o| all.path(o).len());
            assert_eq!(all.above(at), above, "{}", all.path(at));
            for other in 0..all.len() {
                let is_below = other != at && is_in(all.path(at), all.path(other));
                assert_eq!(all.below(at).contains(&other), is_below);
            }
        }
        assert_eq!(all.find("b"), None);
        assert!(!is_in("a", "a-b"));
    }

    /// Both ways to ask for a start give what the definition says.
    #[test]
    fn a_start_is_compared_part_by_part() {
        let paths = paths();
        let all = Folders::new(paths.iter().map(String::as_str));
        let entries = [
            "",
            "a",
            "a-b",
            "a/a",
            "a/a.b",
            "a0/a/a-b",
            "Cargo.toml",
            "a/Cargo.toml",
            "b",
        ];
        for one in entries {
            for other in entries {
                let starts = Starts::new([one.to_string(), other.to_string()]);
                for top in ["", "a", "a/a", "a0"] {
                    let top = all.find(top).unwrap();
                    let spans = starts.spans(&all, top, "Cargo.toml");
                    for at in 0..all.len() {
                        let inside = is_in(all.path(top), all.path(at));
                        let folder = from_folder(all.path(top), all.path(at));
                        let file = match folder {
                            "" => "Cargo.toml".to_string(),
                            _ => format!("{folder}/Cargo.toml"),
                        };
                        let want = inside && (is_in(one, &file) || is_in(other, &file));
                        let text = format!("{one:?} {other:?} {file} from {}", all.path(top));
                        assert_eq!(spans.has(at), want, "{text}");
                        if inside {
                            assert_eq!(starts.has_start_of(&file), want, "{text}");
                        }
                    }
                }
            }
        }
    }
}
