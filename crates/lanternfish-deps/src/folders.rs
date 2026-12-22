//! Folders of a repository in an order in which all that lies below one
//! follows it at once. So the folders above one are found by going from each
//! to the next: no path is looked up once for each folder above it.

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
}

impl<'p> Folders<'p> {
    pub(crate) fn new(paths: impl IntoIterator<Item = &'p str>) -> Self {
        let mut paths: Vec<&str> = paths.into_iter().collect();
        paths.sort_unstable_by(|a, b| order(a, b));
        paths.dedup();
        let mut above = Vec::with_capacity(paths.len());
        let mut open: Vec<usize> = Vec::new();
        for (at, path) in paths.iter().enumerate() {
            while let Some(&last) = open.last() {
                if is_in(paths[last], path) {
                    break;
                }
                open.pop();
            }
            above.push(open.last().copied());
            open.push(at);
        }
        Folders { paths, above }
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
        }
        assert_eq!(all.find("b"), None);
        assert!(!is_in("a", "a-b"));
    }
}
