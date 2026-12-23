//! The globs with which a workspace names its members, for npm, pnpm, yarn
//! and Cargo, and the count of the work that a search for members takes.
//!
//! Both a glob and a path are text that anyone can have written, and there
//! can be many of each. So the steps of all searches of a snapshot are
//! counted, and a search that would take too many ends with [`UsedUp`]. Who
//! asked then has to say that it does not know.

use std::collections::{HashMap, HashSet};

#[cfg(test)]
thread_local! {
    /// The steps taken so far, those of every [`Work`] together.
    pub(crate) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// No [`Work`] has more steps than these.
    pub(crate) static MOST: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

/// Most steps that finding the members of all workspaces of one snapshot may
/// take, for one parser: a fraction of a second. Thousands of packages in a
/// workspace with thousands of globs stay below it.
pub(crate) const MAX_STEPS: usize = 30_000_000;

/// What is left of a number of steps.
#[derive(Debug)]
pub(crate) struct Work {
    left: usize,
}

/// The steps are used up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UsedUp;

impl Work {
    pub(crate) fn new(steps: usize) -> Self {
        #[cfg(test)]
        let steps = steps.min(MOST.get());
        Work { left: steps }
    }

    /// Take steps. Once there are too few, there are none for anyone.
    pub(crate) fn spend(&mut self, steps: usize) -> Result<(), UsedUp> {
        #[cfg(test)]
        STEPS.with(|n| n.set(n.get() + steps));
        match self.left.checked_sub(steps) {
            Some(left) => {
                self.left = left;
                Ok(())
            }
            None => {
                self.left = 0;
                Err(UsedUp)
            }
        }
    }
}

/// For a glob with something that [`Glob`] takes for a letter and npm does
/// not (`{a,b}`, `[ab]`, `@(a|b)`, a backslash): the folder below which it can
/// name others.
pub(crate) fn not_read_below(text: &str) -> Option<String> {
    let text = text.trim().trim_start_matches('!').trim();
    if !text.contains(['{', '[', '(', '\\']) {
        return None;
    }
    let plain = |p: &&str| !p.contains(['*', '?', '{', '[', '(', '\\']);
    let parts = way(text);
    let start: Vec<&str> = parts.into_iter().take_while(plain).collect();
    Some(start.join("/"))
}

/// The parts of a glob, without those that say nothing. `..` takes back the
/// one before it, as npm has it. One that leads out of the workspace stays,
/// and no folder has that name.
fn way(text: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for part in text.split('/').filter(|p| !matches!(*p, "" | ".")) {
        match (part, out.last()) {
            ("..", Some(last)) if *last != ".." => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    out
}

/// The folders of a path.
pub(crate) fn parts(path: &str) -> Vec<&str> {
    path.split('/').filter(|p| !p.is_empty()).collect()
}

/// A glob over folders, read once: `**` stands for any number of folders,
/// `*` and `?` for a part of the name of one.
#[derive(Debug)]
pub(crate) struct Glob<'g> {
    parts: Vec<&'g str>,
    /// How many of the parts are not `**`: a path has at least as many.
    fixed: usize,
}

impl<'g> Glob<'g> {
    pub(crate) fn new(text: &'g str) -> Self {
        let parts = way(text.trim());
        Glob {
            fixed: parts.iter().filter(|p| **p != "**").count(),
            parts,
        }
    }

    /// Whether it names the folder with these parts. The workspace's own
    /// folder has none, and no glob names it.
    pub(crate) fn names(&self, path: &[&str], work: &mut Work) -> Result<bool, UsedUp> {
        work.spend(1)?;
        let exact = self.fixed == self.parts.len();
        if path.is_empty()
            || self.fixed > path.len()
            || (exact && self.fixed != path.len())
            || self.parts.is_empty()
        {
            return Ok(false);
        }
        // What follows a `**` is tried at one folder after the other. Only
        // the last `**` has to be tried again: what matched before it can
        // stay where it is.
        let (mut at, mut folder) = (0, 0);
        let mut again: Option<(usize, usize)> = None;
        while let Some(name) = path.get(folder) {
            match self.parts.get(at) {
                Some(&"**") => {
                    again = Some((at + 1, folder));
                    at += 1;
                    continue;
                }
                Some(part) if part_matches(part, name, work)? => {
                    at += 1;
                    folder += 1;
                    continue;
                }
                _ => {}
            }
            let Some((after, from)) = again else {
                return Ok(false);
            };
            again = Some((after, from + 1));
            (at, folder) = (after, from + 1);
        }
        Ok(self.parts[at..].iter().all(|p| *p == "**"))
    }
}

/// `*` and `?` within the name of one folder.
fn part_matches(part: &str, name: &str, work: &mut Work) -> Result<bool, UsedUp> {
    work.spend(1)?;
    if !part.contains(['*', '?']) {
        return Ok(part == name);
    }
    let (p, n) = (part.as_bytes(), name.as_bytes());
    let (mut at, mut letter) = (0, 0);
    // The last `*`, and the letter up to which it reaches.
    let mut again: Option<(usize, usize)> = None;
    while letter < n.len() {
        work.spend(1)?;
        match p.get(at) {
            Some(b'*') => {
                at += 1;
                again = Some((at, letter));
                continue;
            }
            Some(b'?') => {
                at += 1;
                letter = after_letter(n, letter);
                continue;
            }
            Some(b) if *b == n[letter] => {
                at += 1;
                letter += 1;
                continue;
            }
            _ => {}
        }
        let Some((after, from)) = again else {
            return Ok(false);
        };
        let from = after_letter(n, from);
        again = Some((after, from));
        (at, letter) = (after, from);
    }
    Ok(p[at..].iter().all(|b| *b == b'*'))
}

/// Where the letter that starts at `at` ends: it can have several bytes.
fn after_letter(text: &[u8], at: usize) -> usize {
    let more = text[at + 1..].iter().take_while(|b| **b & 0xC0 == 0x80);
    at + 1 + more.count()
}

/// Whether a glob names the folder `path`, for [`crate::members`]: that caps
/// its globs and their length itself.
pub(crate) fn names_path(glob: &str, path: &str) -> bool {
    let (glob, path) = (Glob::new(glob), parts(path));
    crate::work::step(glob.parts.len() * path.len());
    glob.names(&path, &mut Work::new(usize::MAX)) != Ok(false)
}

/// Whether a glob can name something below the folder `path`: its first
/// parts name that folder, and it has more.
pub(crate) fn names_below(glob: &str, path: &str) -> bool {
    let glob = Glob::new(glob);
    let mut own = glob.parts.iter();
    let mut work = Work::new(usize::MAX);
    for name in parts(path) {
        crate::work::step(1);
        match own.next() {
            Some(&"**") => return true,
            Some(part) if part_matches(part, name, &mut work) != Ok(false) => {}
            _ => return false,
        }
    }
    own.next().is_some()
}

/// The globs of a `package.json` or a `pnpm-workspace.yaml`, in order. One
/// with `!` takes back what those before it name.
#[derive(Debug, Default)]
pub(crate) struct Selection<'g> {
    /// Those with a wildcard: each with its place in the list, and whether it
    /// names members.
    globs: Vec<(usize, Glob<'g>, bool)>,
    /// The others by the folder they name; the last one for each.
    exact: HashMap<String, (usize, bool)>,
    /// How many parts those have.
    depths: HashSet<usize>,
}

impl<'g> Selection<'g> {
    pub(crate) fn new(globs: impl IntoIterator<Item = &'g str>) -> Self {
        let mut out = Selection::default();
        for (at, text) in globs.into_iter().enumerate() {
            let text = text.trim();
            let (text, names) = match text.strip_prefix('!') {
                Some(rest) => (rest.trim(), false),
                None => (text, true),
            };
            let glob = Glob::new(text.strip_suffix("/package.json").unwrap_or(text));
            if text.contains(['*', '?']) {
                out.globs.push((at, glob, names));
            } else {
                out.depths.insert(glob.parts.len());
                out.exact.insert(glob.parts.join("/"), (at, names));
            }
        }
        out
    }

    /// Whether this folder, whose parts are `parts`, is a member: the last
    /// glob that names it decides.
    pub(crate) fn selects(
        &self,
        path: &str,
        parts: &[&str],
        work: &mut Work,
    ) -> Result<bool, UsedUp> {
        let exact = if self.depths.contains(&parts.len()) && !parts.is_empty() {
            work.spend(1 + path.len() / 16)?;
            self.exact.get(path)
        } else {
            None
        };
        for (at, glob, member) in self.globs.iter().rev() {
            if exact.is_some_and(|(exact, _)| exact > at) {
                break;
            }
            if glob.names(parts, work)? {
                return Ok(*member);
            }
        }
        Ok(exact.is_some_and(|(_, member)| *member))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(glob: &str, path: &str) -> bool {
        let mut work = Work::new(MAX_STEPS);
        Glob::new(glob).names(&parts(path), &mut work).unwrap()
    }

    fn selects(globs: &[&str], path: &str) -> bool {
        let mut work = Work::new(MAX_STEPS);
        let all = Selection::new(globs.iter().copied());
        all.selects(path, &parts(path), &mut work).unwrap()
    }

    #[test]
    fn a_glob_names_folders() {
        for (glob, path, want) in [
            ("packages/*", "packages/a", true),
            ("packages/*", "packages/a/b", false),
            ("packages/*", "packages", false),
            ("./packages/*/", "packages/a", true),
            ("packages/**", "packages/a/b", true),
            ("packages/**", "packages", true),
            ("**/x", "a/b/x", true),
            ("**/x", "x", true),
            ("**/x", "x/a", false),
            ("**/a/b", "a/a/b", true),
            ("a/**/b/**/c", "a/b/b/x/c", true),
            ("a/**/b/**/c", "a/x/c/b", false),
            ("**/**", "a", true),
            ("mantine-ui", "mantine-ui", true),
            ("pkg-?", "pkg-a", true),
            ("pkg-?", "pkg-é", true),
            ("pkg-?", "pkg-", false),
            ("*?", "é", true),
            ("*??", "é", false),
            ("a*c*", "abcde", true),
            ("a*c", "abcd", false),
            ("*é", "aéé", true),
            (".", "anything", false),
            ("", "anything", false),
            ("**", "", false),
        ] {
            assert_eq!(names(glob, path), want, "{glob}, {path}");
        }
        // However many folders they have.
        assert!(names(&"*/".repeat(100), &"a/".repeat(100)));
        assert!(!names(&"*/".repeat(100), &"a/".repeat(99)));
    }

    /// Whether a glob leads on below a folder, and what `..` in one does.
    #[test]
    fn a_glob_can_name_what_lies_below_a_folder() {
        for (glob, path, want) in [
            ("p/*", "p", true),
            ("p/*", "p/a", false),
            ("p/*/b", "p/a", true),
            ("p/*", "q", false),
            ("p", "p", false),
            ("p/**", "p/a/b", true),
            ("**/x", "a/b/c", true),
            ("q/../p/*", "p", true),
        ] {
            assert_eq!(names_below(glob, path), want, "{glob} {path}");
        }
        for (glob, path, want) in [
            ("p/../x", "x", true),
            ("p/../x", "p/x", false),
            ("p/q/../../x*", "xy", true),
            ("../x", "x", false),
            ("../../x", "x", false),
        ] {
            assert_eq!(names(glob, path), want, "{glob} {path}");
        }
        assert_eq!(not_read_below("p/../{a,b}"), Some(String::new()));
    }

    #[test]
    fn the_last_glob_that_names_a_folder_decides() {
        for (globs, path, want) in [
            (&["packages/*", "!packages/skip"][..], "packages/a", true),
            (&["packages/*", "!packages/skip"], "packages/skip", false),
            (&["!packages/skip", "packages/*"], "packages/skip", true),
            (&["!packages/skip"], "packages/a", false),
            (&["a/*/package.json", " ! a/b "], "a/c", true),
            (&["a/*/package.json", " ! a/b "], "a/b", false),
            (&["./a//b/", "!a/*"], "a/b", false),
            (&["!a/*", "./a//b/"], "a/b", true),
            (&["a/*", "!a/b"], "a/b", false),
            (&["a/b", "!a/b"], "a/b", false),
            (&["!a/b", "a/b"], "a/b", true),
            (&["", "."], "", false),
            (&[], "a", false),
        ] {
            assert_eq!(selects(globs, path), want, "{globs:?}, {path}");
        }
    }

    /// Every glob over two names and the wildcards against every path, by the
    /// rule itself.
    #[test]
    fn globs_do_what_their_definition_says() {
        fn plain(glob: &[&str], path: &[&str]) -> bool {
            match (glob.first(), path.first()) {
                (None, None) => true,
                (Some(&"**"), _) => {
                    plain(&glob[1..], path) || (!path.is_empty() && plain(glob, &path[1..]))
                }
                (Some(g), Some(p)) => (*g == "*" || g == p) && plain(&glob[1..], &path[1..]),
                _ => false,
            }
        }
        let all = |words: &[&'static str], most: usize| {
            let mut out: Vec<Vec<&'static str>> = vec![vec![]];
            let mut from = 0;
            for _ in 0..most {
                let to = out.len();
                for i in from..to {
                    for w in words {
                        let mut next = out[i].clone();
                        next.push(w);
                        out.push(next);
                    }
                }
                from = to;
            }
            out
        };
        let paths = all(&["a", "b"], 5);
        for glob in all(&["a", "b", "*", "**"], 5).iter().skip(1) {
            for path in paths.iter().skip(1) {
                let got = names(&glob.join("/"), &path.join("/"));
                assert_eq!(got, plain(glob, path), "{glob:?}, {path:?}");
            }
        }
    }

    /// The steps of one glob and one path are at most their product, and no
    /// more are taken than there are.
    #[test]
    fn the_steps_of_a_glob_are_counted_and_capped() {
        let steps = |glob: &str, path: &str| {
            let mut work = Work::new(usize::MAX);
            STEPS.set(0);
            let _ = Glob::new(glob).names(&parts(path), &mut work);
            STEPS.get()
        };
        let deep = "a/".repeat(60);
        assert!(steps(&format!("{}b", "**/a/".repeat(30)), &deep) < 60 * 60);
        assert!(steps(&format!("**/{}b", "a/".repeat(30)), &deep) <= 2 * 60 * 31);
        // One of another length is known at once.
        assert_eq!(steps(&"*/".repeat(59), &deep), 1);
        let letters = "a".repeat(200);
        assert!(steps(&format!("{}b", "*a".repeat(50)), &letters) < 3 * 200 * 50);

        let of = |left: usize| {
            let mut work = Work::new(left);
            let first = Glob::new("a/b").names(&["a", "b"], &mut work);
            (first, work.spend(1).is_ok())
        };
        assert_eq!(of(4), (Ok(true), true));
        assert_eq!(of(3), (Ok(true), false));
        assert_eq!(of(2), (Err(UsedUp), false));
    }

    /// A folder that is named without a wildcard is looked up.
    #[test]
    fn globs_without_a_wildcard_are_not_tried_one_by_one() {
        let texts: Vec<String> = (0..1000).map(|i| format!("packages/p{i}")).collect();
        let all = Selection::new(texts.iter().map(String::as_str));
        let mut work = Work::new(1);
        let path = "packages/p7";
        assert_eq!(all.selects(path, &parts(path), &mut work), Ok(true));
    }

    /// After one search that needs too much, a smaller one gets nothing.
    #[test]
    fn used_up_is_used_up() {
        let mut work = Work::new(10);
        assert_eq!(work.spend(11), Err(UsedUp));
        assert_eq!(work.spend(1), Err(UsedUp));
        assert_eq!(work.spend(0), Ok(()));
    }
}
