//! Which projects the settings of a Gradle build make: their paths, their
//! names and their folders.
//!
//! `include ":a:b"` makes `:a` and `:a:b`, each in the folder of its name
//! below that of the one around it. `project(":a").name = "x"` gives it
//! another name and with it another path, but leaves the paths of those that
//! are below it. `project(":a").projectDir = file("x")` moves it, and only it.
//! The last part of a path always is the name of the project.
//!
//! What a script does is followed in `gradle_unroll.rs`, statement by
//! statement, and [`World`] keeps what the projects are at each point. A
//! statement that may not be run leaves a name that is not known and a folder
//! that is one of two, unless the project is there only where the statement is
//! run too ([`World::is_sure`]). A name or a folder that is not read leaves
//! that of the project open, and where it is not known which project is meant,
//! those of all of them. A project that is named in plain text stays known
//! beside one that is included by a computed path.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::gradle::Tok;
use super::gradle_tree::{Block, parsed};
use super::gradle_unroll::{Scripts, run};
use super::join;

/// A settings script, or one that settings can apply.
#[derive(Debug, Clone, Default)]
pub(crate) struct Layout {
    pub(super) script: Block,
    pub(super) kotlin: bool,
}

/// A name or a path; `None`: one that is not known.
type Name = Option<String>;

/// A folder, from the root of the snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Dir {
    Is(String),
    /// It is not known but for how it starts.
    Starts(String),
    /// One of these.
    Either(Vec<String>),
}

/// A text as far as it is known.
pub(super) type Text = Vec<Piece>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Piece {
    Text(String),
    /// The whole path of a folder of the snapshot.
    Folder(String),
    /// Not known. What has the same number is the same.
    Unread(u32),
}

/// Which project is meant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Which {
    Root,
    /// By its place in [`World`].
    One(usize),
    /// The one that has this path, which nothing that is read includes.
    Path(String),
    /// One right below this path that nothing that is read includes.
    Below(String),
    /// One that is included by a computed path, which starts so. It is none of
    /// those that are named in plain text.
    Another(String),
    /// Some whose paths start so.
    Starts(String),
    Any,
}

/// What a project is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Given {
    Name,
    Dir,
    Script,
}

/// One project of a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Included {
    /// The path that it is included by.
    pub by: String,
    /// The path that it has. `None`: its name is not known.
    pub at: Name,
    /// The last one that it is known to have.
    pub seems: String,
    /// The last folder that it is known to be in.
    seems_in: Option<String>,
    /// Which one is around it: 0 for the root project, and else one more than
    /// its place.
    around: usize,
    pub dir: Dir,
    /// The name of its script, where the settings give it one.
    pub script: Option<String>,
    /// They may give it one that is not read.
    pub script_unread: bool,
    /// Nothing says that it can be left out.
    there: bool,
}

/// The projects of a build.
#[derive(Debug, Clone, Default)]
pub(crate) struct Projects {
    pub all: Vec<Included>,
    /// By its path, and by the one that it is included by; `None`: there are
    /// several.
    of_path: HashMap<String, usize>,
    by: HashMap<String, Option<usize>>,
    /// By its folder; `None`: there are several in it.
    of_dir: HashMap<String, Option<usize>>,

    /// How the paths start of projects that can have other names, and that can
    /// be in other folders.
    named: Vec<String>,
    moved: Vec<String>,
    /// How folders start that any of them can be in.
    places: Vec<String>,
    /// The name of the root project; `None`: it has none, or it is not known.
    pub root: Name,
    /// The settings give the root project a name, but not one that is read.
    pub root_unread: bool,
    /// By the folder that it seems to be in; `None`: there are several.
    seems_in: HashMap<String, Option<usize>>,
    /// How the paths start that are included and not read.
    unread: Vec<String>,
    /// There are some of which not even that is known, or too many.
    unread_any: bool,
    /// They give one a script whose name is not read, and it is none of
    /// [`Projects::all`] or not known which.
    pub script_unread: bool,
    /// They may give any of them one.
    pub script_open: bool,
    /// They say more than is followed, and nothing of them is known.
    lost: bool,
}

/// Which project the script of a folder is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found<'a> {
    /// This one.
    One(&'a Included),
    /// The one that the folder names: nothing says otherwise.
    Folder,
    Unknown,
}

/// Most projects that are read from the settings of one build, and most
/// statements that are for several of them.
const MAX_INCLUDED: usize = 20_000;
const MAX_WIDE: usize = 256;

/// Most folders that one project is held to be in.
const MAX_EITHER: usize = 8;

/// How deep statements stand in one another that may not be run.
const MAX_REGION: usize = 64;

/// How each path and how each folder starts.
pub(super) const ALL: &str = "";

/// Stands for a folder outside of the snapshot.
const OUTSIDE: &str = "\u{0}";

/// Read what a settings script says of its projects.
pub(crate) fn layout(toks: &[Tok], kotlin: bool) -> Layout {
    Layout {
        script: parsed(toks, kotlin),
        kotlin,
    }
}

impl Layout {
    /// Whether it gives projects names or folders itself.
    pub(crate) fn changes(&self) -> bool {
        let folders = BTreeSet::new();
        let mut world = World::new("", &folders);
        run(self, &mut world, &Scripts::none());
        world.changed
    }

    /// The projects of the build whose settings are in the folder `root`.
    /// `folders`: those that have a script of a project. `get`: what the script
    /// with a path says, which starts at the root of the snapshot. `open`:
    /// something else can change every project.
    pub(crate) fn projects(
        &self,
        root: &str,
        folders: &BTreeSet<String>,
        scripts: &Scripts<'_>,
        open: bool,
    ) -> Projects {
        let mut world = World::new(root, folders);
        run(self, &mut world, scripts);
        if open {
            world.open_all();
        }
        world.done()
    }
}

/// The folder `dir` of the build at `root`.
fn below(root: &str, dir: &str) -> String {
    if root == OUTSIDE {
        return OUTSIDE.to_string();
    }
    join(root, dir).unwrap_or(OUTSIDE.to_string())
}

impl Dir {
    pub(super) fn any() -> Dir {
        Dir::Starts(ALL.to_string())
    }

    /// The folder that `path` names, counted from this one.
    pub(super) fn at(&self, path: &Text) -> Dir {
        let mut rest = &path[..];
        let mut from = self.clone();
        let mut out = String::new();
        match rest.first() {
            None => return from,
            Some(Piece::Folder(folder)) => {
                from = Dir::Is(folder.clone());
                rest = &rest[1..];
                match rest.first() {
                    None => return from,
                    Some(Piece::Text(text)) if text.starts_with('/') => {}
                    Some(_) => return Dir::any(),
                }
            }
            Some(Piece::Text(text)) if text.starts_with('/') || text.contains('\\') => {
                return Dir::any();
            }
            // It can be a whole path.
            Some(Piece::Unread(_)) => return Dir::any(),
            Some(Piece::Text(_)) => {}
        }
        let mut known = true;
        for piece in rest {
            match piece {
                Piece::Text(text) if text.contains('\\') => return Dir::any(),
                Piece::Text(text) if known => out.push_str(text),
                // What is filled in can lead up again.
                Piece::Text(text) if text.contains("..") => return Dir::any(),
                Piece::Text(_) => {}
                Piece::Folder(_) => return Dir::any(),
                Piece::Unread(_) => known = false,
            }
        }
        let out = out.trim_start_matches('/');
        let whole = |root: &str| below(root, out);
        // `x/..$y`
        if !known && out.ends_with('.') {
            return Dir::any();
        }
        match from {
            Dir::Is(root) if known => Dir::Is(whole(&root)),
            Dir::Is(root) if root.is_empty() && out.is_empty() => Dir::any(),
            Dir::Is(root) => Dir::Starts(whole(&root)),
            Dir::Either(all) if known => Dir::Either(all.iter().map(|d| whole(d)).collect()),
            Dir::Starts(starts) if !out.contains("..") => Dir::Starts(starts),
            Dir::Either(_) | Dir::Starts(_) => Dir::any(),
        }
    }

    /// The folder around it.
    pub(super) fn parent(&self) -> Dir {
        let up = |dir: &String| {
            if dir == OUTSIDE || dir.is_empty() {
                return None;
            }
            Some(dir.rsplit_once('/').map_or("", |(up, _)| up).to_string())
        };
        match self {
            Dir::Is(dir) => up(dir).map_or_else(Dir::any, Dir::Is),
            Dir::Either(all) => {
                let all: Option<Vec<String>> = all.iter().map(up).collect();
                all.map_or_else(Dir::any, Dir::Either)
            }
            // What is in `x/` is below `x`.
            Dir::Starts(dir) => match dir.rsplit_once('/') {
                Some((up, _)) => Dir::Starts(up.to_string()),
                None => Dir::any(),
            },
        }
    }

    /// The last part of its path.
    pub(super) fn name(&self) -> Option<&str> {
        match self {
            Dir::Is(dir) if dir != OUTSIDE && !dir.is_empty() => dir.rsplit('/').next(),
            _ => None,
        }
    }

    pub(super) fn whole(&self) -> Option<&str> {
        match self {
            Dir::Is(dir) if dir != OUTSIDE => Some(dir),
            _ => None,
        }
    }

    /// One of the two.
    pub(super) fn or(&self, other: &Dir) -> Dir {
        if self == other {
            return self.clone();
        }
        let all = |dir: &Dir| match dir {
            Dir::Is(dir) => Some(vec![dir.clone()]),
            Dir::Either(all) => Some(all.clone()),
            Dir::Starts(_) => None,
        };
        let (Some(mut out), Some(more)) = (all(self), all(other)) else {
            return Dir::any();
        };
        for dir in more {
            if !out.contains(&dir) {
                out.push(dir);
            }
        }
        if out.len() > MAX_EITHER {
            return Dir::any();
        }
        Dir::Either(out)
    }

    /// How it starts, whichever it is.
    fn starts(&self) -> String {
        match self {
            Dir::Is(dir) | Dir::Starts(dir) => dir.clone(),
            Dir::Either(_) => ALL.to_string(),
        }
    }
}

/// Statements that are run only where some condition holds that is not read.
#[derive(Debug, Clone)]
struct Region {
    /// The ones that it is among.
    around: usize,
    depth: usize,
    /// It is run for certain where this project is there and what is around it
    /// is run.
    with: Option<usize>,
    /// Those that are in it, in the order in which they are come to.
    within: Vec<usize>,
    next: usize,
}

/// What the projects of a build are at some point of its settings.
#[derive(Debug)]
pub(super) struct World<'w> {
    /// The folder of the settings.
    pub root: &'w str,
    /// Those that have a script of a project.
    pub folders: &'w BTreeSet<String>,
    all: Vec<Included>,
    /// Where each of them is first included.
    born: Vec<usize>,
    /// Those right below each.
    children: Vec<Vec<usize>>,
    by_path: HashMap<String, usize>,
    out: Projects,
    /// The name of the root project. `None`: the settings give it none.
    root_name: Option<Name>,
    root_dir: Dir,
    /// Whether the name of some project is not known.
    unnamed: bool,
    /// Whether something is included by a path that is not read.
    pub open: bool,
    /// How many changes and projects there were when all of them were opened.
    opened: Option<(usize, usize)>,
    /// Those that are given something or included since then.
    touched: Vec<usize>,
    /// What is included so.
    asked: HashSet<Text>,
    wide: usize,
    regions: Vec<Region>,
    pub region: usize,
    /// Whether a name or a folder is given at all.
    changed: bool,
    /// Goes up with each change of a project.
    pub changes: usize,
    /// How often a project is given something.
    pub given: usize,
}

impl<'w> World<'w> {
    fn new(root: &'w str, folders: &'w BTreeSet<String>) -> World<'w> {
        let first = Included {
            by: ":".to_string(),
            at: Some(":".to_string()),
            seems: ":".to_string(),
            seems_in: None,
            around: 0,
            dir: Dir::Is(root.to_string()),
            script: None,
            script_unread: false,
            there: true,
        };
        let always = Region {
            around: 0,
            depth: 0,
            with: None,
            within: Vec::new(),
            next: 0,
        };
        World {
            root,
            folders,
            all: vec![first],
            born: vec![0],
            children: vec![Vec::new()],
            by_path: HashMap::from([(":".to_string(), 0)]),
            out: Projects::default(),
            root_name: None,
            root_dir: Dir::Is(root.to_string()),
            unnamed: false,
            open: false,
            opened: None,
            touched: Vec::new(),
            asked: HashSet::new(),
            wide: 0,
            regions: vec![always],
            region: 0,
            changed: false,
            changes: 0,
            given: 0,
        }
    }

    // ----------------------------------------------------------- regions

    /// Go into statements that may not be run. `with`: they are wherever that
    /// project is there.
    pub fn enter(&mut self, with: Option<usize>) {
        let around = self.region;
        let new = self.regions.len();
        let Some(of) = self.regions.get_mut(around) else {
            return;
        };
        // Come to again it is the same one.
        let place = of.next;
        of.next += 1;
        let depth = of.depth + 1;
        let known = of.within.get(place).copied();
        let region = known.unwrap_or(new);
        if known.is_none() {
            of.within.push(new);
            self.regions.push(Region {
                around,
                depth,
                with,
                within: Vec::new(),
                next: 0,
            });
        }
        if let Some(of) = self.regions.get_mut(region) {
            (of.next, of.with) = (0, with);
        }
        self.region = region;
    }

    /// Come to what is in this one anew.
    pub fn again(&mut self) {
        if let Some(of) = self.regions.get_mut(self.region) {
            of.next = 0;
        }
    }

    /// Whether the statements that are read now are run wherever those of the
    /// region `inner` are.
    pub fn covers(&self, inner: usize) -> bool {
        let depth = |r: usize| self.regions.get(r).map_or(0, |r| r.depth);
        let outer = depth(self.region);
        if outer > MAX_REGION {
            return false;
        }
        let mut at = inner;
        while depth(at) > outer {
            at = self.regions.get(at).map_or(0, |r| r.around);
        }
        at == self.region
    }

    /// The same of the project `one`: whether they are run wherever it is
    /// there.
    fn is_sure(&self, one: usize) -> bool {
        let Some(born) = self.born.get(one).copied() else {
            return false;
        };
        let mut sees = World::covers_from(&self.regions, self.region, born);
        let mut at = self.region;
        while !sees && self.regions.get(at).is_some_and(|r| r.with == Some(one)) {
            at = self.regions.get(at).map_or(0, |r| r.around);
            sees = World::covers_from(&self.regions, at, born);
        }
        sees
    }

    fn covers_from(regions: &[Region], outer: usize, inner: usize) -> bool {
        let depth = |r: usize| regions.get(r).map_or(0, |r| r.depth);
        if depth(outer) > MAX_REGION {
            return false;
        }
        let mut at = inner;
        while depth(at) > depth(outer) {
            at = regions.get(at).map_or(0, |r| r.around);
        }
        at == outer
    }

    /// The innermost region that both are in.
    fn both(&self, a: usize, b: usize) -> usize {
        let of = |r: usize| self.regions.get(r).map_or((0, 0), |r| (r.around, r.depth));
        let (mut a, mut b) = (a, b);
        while a != b {
            if of(a).1 >= of(b).1 {
                a = of(a).0;
            } else {
                b = of(b).0;
            }
        }
        a
    }

    // ---------------------------------------------------------- projects

    fn is_wide(&mut self) {
        self.wide += 1;
        if self.wide > MAX_WIDE {
            self.lose();
        }
    }

    pub fn is_lost(&self) -> bool {
        self.out.lost
    }

    /// There is more than is followed.
    pub fn lose(&mut self) {
        self.out.lost = true;
        self.changed = true;
    }

    /// Any project can have another name and be in another folder.
    pub fn open_all(&mut self) {
        // Nothing is given or included since the last time.
        if self.opened == Some((self.changes, self.all.len())) {
            return;
        }
        let changed = self.changed;
        if self.opened.is_some() {
            self.open_again();
        } else {
            self.give(&Which::Any, Given::Name, None);
            self.give(&Which::Any, Given::Dir, None);
        }
        self.touched.clear();
        self.out.script_open = true;
        self.open = true;
        self.opened = Some((self.changes, self.all.len()));
        self.changed = changed;
    }

    /// The same where all of them were opened before: those that are given
    /// something or included since.
    fn open_again(&mut self) {
        self.is_wide();
        self.changed = true;
        self.given += 1;
        self.root_name = Some(None);
        self.root_dir = Dir::any();
        for one in std::mem::take(&mut self.touched) {
            let Some(own) = self.all.get_mut(one) else {
                continue;
            };
            if let Some(at) = own.at.take() {
                self.changes += 1;
                if self.by_path.get(&at) == Some(&one) {
                    self.by_path.remove(&at);
                }
            }
            if own.dir != Dir::any() {
                own.dir = Dir::any();
                self.changes += 1;
            }
        }
        self.unnamed = true;
    }

    /// The name of a script is given in a way that is not read.
    pub fn name_scripts(&mut self) {
        self.out.script_unread = true;
    }

    /// `include ":a:b"`, whose path is `path`.
    pub fn include(&mut self, path: &str) {
        let before = self.all.len();
        let Some(one) = self.find(path) else {
            return;
        };
        if one >= before || self.is_there(one) {
            return;
        }
        // It may not have been there up to now, and is as it is made then.
        let region = self.region;
        let mut at = Some(one);
        while let Some(i) = at.filter(|i| *i > 0 && !self.is_there(*i)) {
            let Some(born) = self.born.get(i).copied() else {
                return;
            };
            let both = self.both(born, region);
            let Some(own) = self.all.get(i) else {
                return;
            };
            // Under the path that it is asked for by now.
            let name = own.at.as_ref().and_then(|at| at.rsplit(':').next());
            let above = self.all.get(own.around);
            let new = above.zip(name).map(|(a, name)| place_below(&a.dir, name));
            let around = own.around;
            self.move_to(i, &new.unwrap_or_else(Dir::any), false);
            if let Some(born) = self.born.get_mut(i) {
                *born = both;
            }
            at = Some(around);
        }
    }

    /// Whether a project is there wherever this is run.
    fn is_there(&self, one: usize) -> bool {
        let born = self.born.get(one).copied().unwrap_or(0);
        World::covers_from(&self.regions, born, self.region)
    }

    /// `includeFlat "x"`: the folder beside that of the build.
    pub fn include_beside(&mut self, name: &str) {
        let before = self.all.len();
        let dir = Dir::Is(below(self.root, &format!("../{name}")));
        let Some(one) = self.find(&format!(":{name}")) else {
            return;
        };
        if one >= before {
            if let Some(one) = self.all.get_mut(one) {
                one.seems_in = dir.whole().map(str::to_string);
                one.dir = dir;
            }
        } else if self.all.get(one).is_some_and(|one| one.dir != dir) && !self.is_there(one) {
            self.move_to(one, &dir, false);
        }
    }

    /// Something is included by a path that is not read but for its start.
    pub fn include_unread(&mut self, path: Text) {
        let starts = match path.first() {
            Some(Piece::Text(text)) => format!(":{}", text.trim_start_matches(':')),
            _ => ":".to_string(),
        };
        self.open = true;
        if !path.contains(&Piece::Unread(u32::MAX)) {
            self.asked.insert(bare(path));
        }
        let unread = &mut self.out.unread;
        if starts == ":" || unread.len() >= MAX_WIDE {
            self.out.unread_any = true;
        } else if !unread.contains(&starts) {
            unread.push(starts);
        }
    }

    /// The project that `project(path)` is.
    pub fn named(&self, path: &Text) -> Which {
        match &path[..] {
            [Piece::Text(path)] if path == ":" => return Which::Root,
            [Piece::Text(path)] => {
                let path = format!(":{}", path.trim_start_matches(':'));
                return match self.by_path.get(&path) {
                    Some(0) => Which::Root,
                    Some(one) => Which::One(*one),
                    None => Which::Path(path),
                };
            }
            _ => {}
        }
        // `project(":a-$it")`: the root project is none of them.
        let Some(Piece::Text(starts)) = path.first().filter(|_| path.len() > 1) else {
            return Which::Any;
        };
        if !starts.starts_with(':') {
            return Which::Any;
        }
        if self.asked.contains(&bare(path.clone())) {
            Which::Another(starts.clone())
        } else {
            Which::Starts(starts.clone())
        }
    }

    /// The one that is in a folder, as `project(file("x"))` finds it.
    pub fn in_dir(&self, dir: &Dir) -> Which {
        let known = |one: &&Included| matches!(one.dir, Dir::Is(_));
        let all = self.all.iter().all(|one| known(&one));
        let mut here = (0..self.all.len()).filter(|i| self.all[*i].dir == *dir);
        match (here.next(), here.next()) {
            (Some(0), None) if all => Which::Root,
            (Some(one), None) if all && dir.whole().is_some() => Which::One(one),
            _ => Which::Any,
        }
    }

    /// The one that `which` is, if it is known.
    pub fn one(&self, which: &Which) -> Option<&Included> {
        match which {
            Which::Root => self.all.first(),
            Which::One(one) => self.all.get(*one),
            Which::Path(path) => self.by_path.get(path).and_then(|one| self.all.get(*one)),
            Which::Below(_) | Which::Another(_) | Which::Starts(_) | Which::Any => None,
        }
    }

    pub fn name_of_root(&self) -> Name {
        self.root_name.clone().flatten()
    }

    pub fn dir_of(&self, which: &Which) -> Dir {
        match which {
            Which::Root => self.root_dir.clone(),
            which => self.one(which).map_or_else(Dir::any, |one| one.dir.clone()),
        }
    }

    /// Those right below it, and whether each is there for certain.
    pub fn below(&self, which: &Which) -> Vec<(usize, bool)> {
        let one = match which {
            Which::Root => Some(0),
            Which::One(one) => Some(*one),
            Which::Path(path) => self.by_path.get(path).copied(),
            _ => None,
        };
        let of = one.and_then(|one| self.children.get(one));
        let of = of.into_iter().flatten();
        of.map(|one| (*one, self.is_there(*one))).collect()
    }

    /// The one around it.
    pub fn above(&self, which: &Which) -> Which {
        match self.one(which).map(|one| one.around) {
            Some(0) => Which::Root,
            Some(one) => Which::One(one),
            None => Which::Any,
        }
    }

    /// The project that is included by `path`, with all that are around it.
    /// `None`: there are too many.
    fn find(&mut self, path: &str) -> Option<usize> {
        if let Some(known) = self.by_path.get(path) {
            return Some(*known);
        }
        let mut above = 0;
        let mut at = String::new();
        for part in path.split(':').filter(|p| !p.is_empty()) {
            at = format!("{at}:{part}");
            if let Some(known) = self.by_path.get(&at) {
                above = *known;
                continue;
            }
            if self.all.len() > MAX_INCLUDED {
                self.lose();
                return None;
            }
            let dir = self.all.get(above).map(|one| place_below(&one.dir, part));
            let new = self.all.len();
            let dir = dir.unwrap_or_else(Dir::any);
            self.all.push(Included {
                by: at.clone(),
                at: Some(at.clone()),
                seems: at.clone(),
                seems_in: dir.whole().map(str::to_string),
                around: above,
                dir,
                script: None,
                script_unread: false,
                there: false,
            });
            self.born.push(self.region);
            self.touched.push(new);
            self.children.push(Vec::new());
            if let Some(of) = self.children.get_mut(above) {
                of.push(new);
            }
            self.changes += 1;
            above = new;
            self.by_path.insert(at.clone(), above);
        }
        Some(above)
    }

    fn rename(&mut self, one: usize, name: Option<&str>, sure: bool) {
        let around = self.all.get(one).map_or(0, |one| one.around);
        let above = self.all.get(around).and_then(|one| one.at.as_ref());
        let above = above.map(|at| at.trim_end_matches(':').to_string());
        let mut at = name.and_then(|name| Some(format!("{}:{name}", above?)));
        let Some(own) = self.all.get_mut(one) else {
            return;
        };
        if own.at == at && at.is_some() {
            return;
        }
        if !sure {
            at = None;
        }
        self.changes += usize::from(own.at != at);
        let old = std::mem::replace(&mut own.at, at.clone());
        if let Some(at) = &at {
            own.seems.clone_from(at);
        }
        if let Some(old) = old.filter(|old| self.by_path.get(old) == Some(&one)) {
            self.by_path.remove(&old);
        }
        self.unnamed |= at.is_none();
        if let Some(at) = at {
            self.touched.push(one);
            self.by_path.insert(at, one);
        }
    }

    fn move_to(&mut self, one: usize, dir: &Dir, sure: bool) {
        let Some(own) = self.all.get_mut(one) else {
            return;
        };
        let dir = if sure { dir.clone() } else { dir.or(&own.dir) };
        // One of the same ones in another order is no change.
        let same = match (&own.dir, &dir) {
            (Dir::Either(a), Dir::Either(b)) => {
                a.len() == b.len() && a.iter().all(|d| b.contains(d))
            }
            (a, b) => a == b,
        };
        if !same {
            if let Some(dir) = dir.whole() {
                own.seems_in = Some(dir.to_string());
            }
            own.dir = dir;
            self.changes += 1;
            self.touched.push(one);
        }
    }

    /// Give a project a name, a folder or a script. `None`: it is not known.
    pub fn give(&mut self, which: &Which, what: Given, value: Option<Value<'_>>) {
        self.changed |= what != Given::Script;
        self.given += 1;
        let name = match &value {
            Some(Value::Name(name)) => Some(*name),
            _ => None,
        };
        let dir = match &value {
            Some(Value::Dir(dir)) => (*dir).clone(),
            _ => Dir::any(),
        };
        let begins = dir.starts();
        match which {
            Which::Root => match what {
                Given::Name => {
                    let new = Some(name.map(str::to_string).filter(|_| self.region == 0));
                    if self.root_name != new && self.root_name != Some(name.map(str::to_string)) {
                        self.root_name = new;
                        self.changes += 1;
                    }
                }
                // Those of all the others can move with it.
                Given::Dir => {
                    self.root_dir = Dir::any();
                    self.give(&Which::Starts(ALL.to_string()), what, None);
                }
                Given::Script => {}
            },
            Which::One(_) | Which::Path(_) => {
                let before = self.all.len();
                let one = match which {
                    Which::One(one) => Some(*one),
                    Which::Path(path) => self.find(path),
                    _ => None,
                };
                let Some(one) = one else {
                    return;
                };
                // It can be one whose name is not known.
                if one >= before && self.unnamed && what != Given::Script {
                    push(&mut self.out.named, ALL);
                }
                let sure = self.is_sure(one);
                match what {
                    Given::Name => self.rename(one, name, sure),
                    Given::Dir => self.move_to(one, &dir, sure),
                    Given::Script => {
                        if let Some(own) = self.all.get_mut(one) {
                            let new = name.map(str::to_string);
                            if own.script != new || new.is_none() {
                                own.script_unread = !sure || new.is_none();
                                own.script = new.filter(|_| sure);
                            }
                        }
                    }
                }
            }
            Which::Below(path) | Which::Another(path) => {
                let starts = match which {
                    Which::Below(_) => format!("{}:", path.trim_end_matches(':')),
                    _ => path.clone(),
                };
                match what {
                    Given::Name => {
                        push(&mut self.out.named, &starts);
                        self.unnamed |= matches!(which, Which::Another(_));
                    }
                    Given::Dir => {
                        push(&mut self.out.moved, &starts);
                        push(&mut self.out.places, &begins);
                    }
                    Given::Script => self.out.script_unread = true,
                }
                if self.out.named.len().max(self.out.places.len()) > MAX_WIDE {
                    self.lose();
                }
            }
            Which::Starts(_) | Which::Any => {
                if *which == Which::Any && what == Given::Name {
                    self.root_name = Some(None);
                }
                if *which == Which::Any && what == Given::Dir {
                    self.root_dir = Dir::any();
                }
                let starts = match which {
                    Which::Starts(starts) => starts.as_str(),
                    _ => ALL,
                };
                self.is_wide();
                let of = self
                    .all
                    .iter_mut()
                    .skip(1)
                    .filter(|one| one.may_start(starts));
                match what {
                    Given::Name => {
                        for one in of {
                            self.changes += usize::from(one.at.take().is_some());
                        }
                        (self.by_path).retain(|path, _| path == ":" || !path.starts_with(starts));
                        push(&mut self.out.named, starts);
                        self.unnamed = true;
                    }
                    Given::Dir => {
                        let new = Dir::Starts(begins.clone());
                        for one in of {
                            // It can stay where it is, and one that is not in
                            // the folder of its path is not looked for there.
                            let place = below(self.root, &one.by[1..].replace(':', "/"));
                            let is_there = one.dir == Dir::Is(place) || one.dir == new;
                            let new = if is_there { new.clone() } else { Dir::any() };
                            self.changes += usize::from(one.dir != new);
                            one.dir = new;
                        }
                        push(&mut self.out.moved, starts);
                        push(&mut self.out.places, &begins);
                    }
                    Given::Script => {
                        of.for_each(|one| one.script_unread = true);
                        self.out.script_unread = true;
                    }
                }
            }
        }
    }

    /// The projects as they are at the end.
    fn done(self) -> Projects {
        let there: Vec<bool> = (0..self.all.len()).map(|i| self.is_there(i)).collect();
        let mut out = self.out;
        out.root = self.root_name.clone().flatten();
        out.root_unread = self.root_name == Some(None);
        for (i, one) in self.all.iter().enumerate() {
            match &one.dir {
                Dir::Is(dir) => {
                    // Two projects can have one folder.
                    let of = out.of_dir.entry(dir.clone());
                    of.and_modify(|of| *of = None).or_insert(Some(i));
                }
                Dir::Starts(dir) => out.places.push(dir.clone()),
                Dir::Either(dirs) => {
                    for dir in dirs {
                        out.of_dir.insert(dir.clone(), None);
                        let of = out.seems_in.entry(dir.clone());
                        of.and_modify(|of| *of = None).or_insert(Some(i));
                    }
                }
            }
        }
        for (i, one) in self.all.iter().enumerate().skip(1) {
            let either = matches!(&one.dir, Dir::Either(_));
            if let Some(dir) = one.seems_in.as_ref().filter(|_| !either) {
                let of = out.seems_in.entry(dir.clone());
                of.and_modify(|of| *of = None).or_insert(Some(i));
            }
        }
        // Each of them is looked at for each folder.
        out.places.sort_unstable();
        out.places.dedup();
        let mut all = self.all;
        for (one, there) in all.iter_mut().zip(there) {
            one.there = there;
        }
        all.remove(0);
        let paths = (all.iter().enumerate()).filter_map(|(i, one)| Some((one.at.clone()?, i)));
        out.of_path = paths.collect();
        for (i, one) in all.iter().enumerate() {
            let of = out.by.entry(one.by.clone());
            of.and_modify(|of| *of = None).or_insert(Some(i));
        }
        out.all = all;
        out
    }
}

/// What a project is given.
#[derive(Debug, Clone, Copy)]
pub(super) enum Value<'v> {
    Name(&'v str),
    Dir(&'v Dir),
}

/// Add `one` to the texts that others start with.
fn push(all: &mut Vec<String>, one: &str) {
    if !all.iter().any(|known| known == one) {
        all.push(one.to_string());
    }
}

/// A path without the first `:`.
fn bare(mut path: Text) -> Text {
    if let Some(Piece::Text(first)) = path.first_mut() {
        *first = first.trim_start_matches(':').to_string();
        if first.is_empty() {
            path.remove(0);
        }
    }
    path
}

/// The folder of the project `name` that is made below the one in `dir`.
fn place_below(dir: &Dir, name: &str) -> Dir {
    match dir {
        Dir::Is(dir) => Dir::Is(below(dir, name)),
        Dir::Either(dirs) => Dir::Either(dirs.iter().map(|dir| below(dir, name)).collect()),
        Dir::Starts(dir) => Dir::Starts(dir.clone()),
    }
}

impl Included {
    /// Whether its path can start so.
    fn may_start(&self, starts: &str) -> bool {
        self.at.as_ref().is_none_or(|at| at.starts_with(starts))
    }
}

impl Projects {
    /// The project whose folder is `dir`, which is `path` where nothing says
    /// otherwise.
    pub(crate) fn of(&self, dir: &str, path: &str) -> Found<'_> {
        if self.lost {
            return Found::Unknown;
        }
        match self.of_dir.get(dir) {
            // The root project is the first of them.
            Some(Some(i)) => match i.checked_sub(1).and_then(|i| self.all.get(i)) {
                Some(one) if one.at.is_some() => Found::One(one),
                _ => Found::Unknown,
            },
            Some(None) => Found::Unknown,
            None if self.places.iter().any(|starts| dir.starts_with(starts)) => Found::Unknown,
            None => {
                let starts = |all: &[String]| all.iter().any(|s| path.starts_with(s.as_str()));
                let taken = self.by.contains_key(path) || self.of_path.contains_key(path);
                // One around it that is not in the folder of its path, or has
                // another name, takes those below along or leaves them behind.
                let ends = path.match_indices(':').map(|(end, _)| end);
                let around = ends.filter_map(|end| self.by.get(path.get(..end)?));
                let mut around = around.map(|of| of.and_then(|i| self.all.get(i)));
                let moved = around.any(|one| {
                    one.is_none_or(|one| {
                        one.at.as_ref() != Some(&one.by) || !self.is_in_place(one, dir, path)
                    })
                });
                if starts(&self.named) || starts(&self.moved) || taken || moved {
                    Found::Unknown
                } else {
                    Found::Folder
                }
            }
        }
    }

    /// Whether `one`, which is around `path`, is in the folder of that name
    /// around `dir`.
    fn is_in_place(&self, one: &Included, dir: &str, path: &str) -> bool {
        let more = path.len().checked_sub(one.by.len());
        let end = more.and_then(|more| dir.len().checked_sub(more));
        end.and_then(|end| dir.get(..end))
            .is_some_and(|dir| one.dir == Dir::Is(dir.to_string()))
    }

    /// The folders that a project can be in, and how those start where more is
    /// not known.
    pub(crate) fn folders(&self) -> (impl Iterator<Item = &str>, impl Iterator<Item = &str>) {
        let known = self.all.iter().flat_map(|one| match &one.dir {
            Dir::Is(dir) => std::slice::from_ref(dir),
            Dir::Either(dirs) => dirs,
            Dir::Starts(_) => &[],
        });
        let starts = self.places.iter().filter(|starts| *starts != ALL);
        (known.map(String::as_str), starts.map(String::as_str))
    }

    /// The folders of those that they seem to be in, where that is not known.
    pub(crate) fn seem_in(&self) -> impl Iterator<Item = &str> {
        let open = self
            .all
            .iter()
            .filter(|one| matches!(one.dir, Dir::Starts(_)));
        open.filter_map(|one| one.seems_in.as_deref())
    }

    /// Whether a project of these settings can be in the folder `dir`, which is
    /// that of `path` where nothing says otherwise.
    pub(crate) fn can_be_in(&self, dir: &str, path: &str) -> bool {
        self.lost
            || self.of_dir.contains_key(dir)
            || self.places.iter().any(|starts| dir.starts_with(starts))
            || self.unread_any
            || self.may_include(path)
    }

    /// Whether a project at `path` can be included by a path that is not read
    /// but for its start.
    pub(crate) fn may_include(&self, path: &str) -> bool {
        self.unread.iter().any(|starts| path.starts_with(starts))
    }

    /// Whether one that these settings include can be in the folder `dir`.
    pub(crate) fn has(&self, dir: &str) -> bool {
        self.of_dir.get(dir).is_some_and(|of| *of != Some(0))
    }

    /// Whether the project at `path` can be the one in the folder `dir`.
    pub(crate) fn can_be(&self, path: &str, dir: &str) -> bool {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        !matches!(one, Some(Included { dir: Dir::Is(of), .. }) if of != dir)
    }

    /// What the script of the folder `dir` looks like the one of.
    pub(crate) fn guess(&self, dir: &str) -> Option<&Included> {
        let one = self.of_dir.get(dir).filter(|of| of.is_some());
        let one = one.or_else(|| self.seems_in.get(dir));
        self.all.get(one.copied().flatten()?.checked_sub(1)?)
    }

    /// The project that is included by `path`, or `Some(None)` where there are
    /// several.
    fn included(&self, path: &str) -> Option<Option<&Included>> {
        let one = self.by.get(path)?;
        Some(one.and_then(|i| self.all.get(i)))
    }

    /// Whether the folder of the project at `path` is known. One that no
    /// settings name is in that of its path, unless some are elsewhere.
    pub(crate) fn is_placed(&self, path: &str) -> bool {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        let one = one.map(Some).or_else(|| self.included(path));
        match one {
            Some(one) => one.is_some_and(|one| matches!(one.dir, Dir::Is(_))),
            None => {
                let mut open = self.moved.iter().chain(&self.named);
                !self.lost && !open.any(|starts| path.starts_with(starts))
            }
        }
    }

    /// The project at `path`. One whose name is not known goes by the path that
    /// it is included by.
    fn at(&self, path: &str) -> Option<&Included> {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        one.or_else(|| self.included(path).flatten().filter(|one| one.at.is_none()))
    }

    /// The folder of the project at `path`, where that is known.
    pub(crate) fn dir_of(&self, path: &str) -> Option<&str> {
        self.at(path)?.dir.whole()
    }

    /// Whether the folder of the project at `path` is not known at all.
    pub(crate) fn is_anywhere(&self, path: &str) -> bool {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        one.is_some_and(|one| matches!(&one.dir, Dir::Starts(_)))
    }

    /// Whether the project at `path`, which a script names, is there for
    /// certain: these settings include it, or none that they include is known.
    pub(crate) fn is_there(&self, path: &str) -> bool {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        // One whose name is not known goes by the path that it is included by.
        let open = || self.included(path).flatten().filter(|one| one.at.is_none());
        one.or_else(open)
            .map_or(self.all.is_empty(), |one| one.there)
    }

    /// Whether a project surely has the path `at`, if there is one.
    pub(crate) fn is_a_path(&self, at: &str) -> bool {
        let other = || {
            self.included(at)
                .is_none_or(|one| one.is_some_and(|one| one.at.is_some()))
        };
        self.of_path.contains_key(at)
            || (other() && !self.named.iter().any(|starts| at.starts_with(starts)))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::rc::Rc;

    use super::super::gradle::{Kind, lex};
    use super::super::gradle_unroll::{MAX_APPLIED, MAX_READ, MAX_STEPS};
    use super::*;

    /// The projects of settings that can apply the scripts that `get` has.
    fn read(
        toks: &[Tok],
        kotlin: bool,
        folders: &BTreeSet<String>,
        get: &dyn Fn(&str) -> Option<Rc<Layout>>,
    ) -> Projects {
        let has = |path: &str| get(path).is_some();
        let scripts = Scripts {
            get,
            has: &has,
            plugin: &|_| None,
            all: &BTreeSet::new(),
        };
        layout(toks, kotlin).projects("", folders, &scripts, false)
    }

    fn projects(settings: &str, kotlin: bool) -> Projects {
        let toks = lex(settings, kotlin, 8);
        read(&toks, kotlin, &BTreeSet::new(), &|_| None)
    }

    /// Path and folder of each project, `?` for what is not known.
    pub(in super::super) fn all(settings: &str, kotlin: bool) -> String {
        texts(&projects(settings, kotlin))
    }

    /// Note where the projects are not those that are wanted.
    pub(in super::super) fn differ(bad: &mut Vec<String>, settings: &str, is: String, want: &str) {
        if is != want {
            bad.push(format!("{settings}\n  is   {is}\n  want {want}"));
        }
    }

    fn texts(of: &Projects) -> String {
        let texts = of.all.iter().map(|one| {
            let dir = match &one.dir {
                Dir::Is(dir) if dir == OUTSIDE => "outside".to_string(),
                Dir::Is(dir) => dir.clone(),
                Dir::Starts(dir) => format!("{dir}?"),
                Dir::Either(dirs) => dirs.join("|"),
            };
            format!("{}@{dir}", one.at.as_deref().unwrap_or("?"))
        });
        texts.collect::<Vec<_>>().join(" ")
    }

    /// The projects of a build. By Gradle 7.6, 8.14 and 9.2, as `gradle
    /// projects` has them.
    #[test]
    fn settings_say_which_projects_there_are() {
        let mut bad = Vec::new();
        for (settings, want) in [
            ("include 'a:b'", ":a@a :a:b@a/b"),
            ("include(':a:', 'c')", ":a@a :c@c"),
            // Those below it keep their paths.
            ("include 'a:b'\nproject(':a').name = 'z'", ":z@a :a:b@a/b"),
            (
                "include 'a:b'\nproject(':a').name = 'z'\nproject(':a:b').name = 'y'",
                ":z@a :z:y@a/b",
            ),
            (
                "include 'a'\nproject(':a').name = 'z'\ninclude 'z:q'",
                ":z@a :z:q@a/q",
            ),
            (
                "include 'a'\nproject(':a').name = 'z'\ninclude 'a'",
                ":z@a :a@a",
            ),
            // One that is moved leaves those there are where they are.
            (
                "include 'a:b'\nproject(':a').projectDir = file('x')",
                ":a@x :a:b@a/b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file('x')\ninclude 'a:b'",
                ":a@x :a:b@x/b",
            ),
            (
                "include 'a'\nproject(':a').name = 'q'\nproject(':q').projectDir = file('x')",
                ":q@x",
            ),
            (
                "include 'a'\nproject(':a').name = 'q'\nproject(':q').name = 'r'",
                ":r@a",
            ),
            ("include 'a'\nfindProject(':a')?.name = 'q'", ":q@a"),
            ("include 'a'\nproject(':a').setName('q')", ":q@a"),
            ("include 'a'\nproject(':a').with { name = 'q' }", ":q@a"),
            (
                "include 'a'\nproject(':a').with { projectDir = file('x') }",
                ":a@x",
            ),
            ("include 'a'\nwith(project(':a')) { name = 'q' }", "?@?"),
            (
                "include 'a'\nproject(':a').projectDir = new File('x')",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = 'x' as File",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = new File(settingsDir, './x/y')",
                ":a@x/y",
            ),
            (
                "include 'a'\nproject(':a').projectDir = new File(rootProject.projectDir, 'x')",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"$rootDir/x\")",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"${rootDir}/x\")",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = rootDir.resolve('x')",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').setProjectDir(file('x'))",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file('../x')",
                ":a@outside",
            ),
            ("includeFlat 'x'", ":x@outside"),
            // What is computed.
            ("include 'a', 'b'\nproject(':a').name = 'x' + y", "?@a :b@b"),
            ("include 'a', 'b'\nproject(':a').name = \"$x\"", "?@a :b@b"),
            (
                "include 'a', 'b'\nproject(':a').projectDir = x",
                ":a@? :b@b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"x/$y\")",
                ":a@x?",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"x/$y/../z\")",
                ":a@?",
            ),
            ("include 'a'\nproject(':a').projectDir = file('/x')", ":a@?"),
            ("include 'a', 'b'\nproject(\":a$x\").name = 'z'", "?@a :b@b"),
            (
                "include 'a', 'b'\nproject(\":a$x\").projectDir = file('z')",
                ":a@z? :b@b",
            ),
            ("include 'a', 'b'\nproject(x).name = 'z'", "?@a ?@b"),
            (
                "include 'a', 'b'\nrootProject.children.each { it.name = z }",
                "?@a ?@b",
            ),
            (
                "include 'a:c', 'b'\nproject(':a').children.each { it.name = z }",
                ":a@a ?@a/c :b@b",
            ),
            (
                "include 'a'\nfor (p in rootProject.children) { p.name = z }",
                "?@a",
            ),
            ("include 'a'\nrootProject.projectDir = file('x')", ":a@?"),
            // One that is not called does nothing, and one that is handed on may.
            ("include 'a'\ndef f(p) { p.name = 'z' }", ":a@a"),
            (
                "include 'a'\ndef f(p) { p.name = 'z' }\nx.each(this.&f)",
                "?@a",
            ),
            // One that may be so.
            ("include 'a'\nif (x) project(':a').name = 'z'", "?@a"),
            (
                "include 'a'\nif (x) project(':a').projectDir = file('z')",
                ":a@z|a",
            ),
            ("include 'a'\nif (x) { project(':a').name = 'z' }", "?@a"),
            // Behind the same condition as the project it is certain.
            (
                "if (x) {\n include 'a'\n project(':a').name = 'z'\n}",
                ":z@a",
            ),
            (
                "if (x) {\n include 'a'\n project(':a').projectDir = file('z')\n}",
                ":a@z",
            ),
            (
                "if (x) {\n include 'a'\n if (y) project(':a').name = 'z'\n}",
                "?@a",
            ),
            (
                "if (x) {\n include 'a'\n if (y) return\n project(':a').name = 'z'\n}",
                "?@a",
            ),
            (
                "if (x) {\n include 'a'\n if (y) { return }\n project(':a').name = 'z'\n}",
                "?@a",
            ),
            // That is something else.
            ("include 'a'\nif (project(':a').name == 'z') { }", ":a@a"),
            ("include 'a'\nif (p.name =~ /x/) { }", ":a@a"),
            ("include 'a'\nmaven(name: 'x')", "?@?"),
            (
                "include 'a'\npluginManagement { repositories { maven { name = 'x' } } }",
                ":a@a",
            ),
            ("include 'a'\ndef name = 'x'\nname = 'y'", ":a@a"),
            ("include 'a'\ndef file = file('x')", ":a@a"),
            (
                "include 'a'\npluginManagement { repositories.each { it.name = 'x' } }",
                ":a@a",
            ),
            // A variable comes before what the closure is run on.
            (
                "include 'a'\ndef name = 'x'\nproject(':a').with { name = 'y' }",
                ":a@a",
            ),
            // The script says itself what these are.
            ("include 'a'\ndef file(x) { x }", ":a@a"),
            ("include 'a'\ndef rootDir = x", ":a@a"),
            ("fileTree('x') { include '**/a.gradle' }", ""),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        for (settings, want) in [
            (
                "include(\"a\")\nproject(\":a\").apply { name = \"q\" }",
                ":q@a",
            ),
            (
                "include(\"a\")\nproject(\":a\").projectDir = File(rootDir, \"x\")",
                ":a@x",
            ),
            ("include(\"a\")\nproject(\":a\")!!.name = \"q\"", ":q@a"),
            (
                "include(\"a\")\nrootProject.children.forEach { it.name = q }",
                "?@a",
            ),
            ("include(\"a\")\nmaven(name = \"x\")", "?@?"),
            (
                "include(\"a\")\nproject(\":a\").apply { f(name = \"x\") }",
                "?@?",
            ),
            ("include(\"a\")\nfun include(x: String) = 1", ""),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// The same of settings that apply scripts.
    fn all_with(settings: &str, kotlin: bool, applied: &[(&str, &str)]) -> String {
        let get = |path: &str| {
            let (_, text) = applied.iter().find(|(name, _)| *name == path)?;
            Some(Rc::new(layout(&lex(text, kotlin, 8), kotlin)))
        };
        texts(&read(
            &lex(settings, kotlin, 8),
            kotlin,
            &BTreeSet::new(),
            &get,
        ))
    }

    /// Loops over what is written out, functions and variables. By Gradle 7.6,
    /// 8.14 and 9.2.
    #[test]
    fn settings_that_say_it_in_loops_and_functions_are_read() {
        let mut bad = Vec::new();
        for (settings, want) in [
            // Loops over a list.
            (
                "include 'x-bom'\n['a','b'].each { include \"x-$it\"; project(\":x-$it\").projectDir = file(\"mods/x-$it\") }",
                ":x-bom@x-bom :x-a@mods/x-a :x-b@mods/x-b",
            ),
            ("['a', 'b'].each { m -> include m }", ":a@a :b@b"),
            ("['a', 'b'].each { String m -> include m }", ":a@a :b@b"),
            ("(['a', 'b']).each { include it }", ":a@a :b@b"),
            ("(['a', 'b'] as Set).each { include it }", ":a@a :b@b"),
            ("for (m in ['a', 'b']) include m", ":a@a :b@b"),
            ("for (String m : ['a', 'b']) { include m }", ":a@a :b@b"),
            ("def all = ['a', 'b']\nall.each { include it }", ":a@a :b@b"),
            (
                "List<String> all = ['a', 'b']\nfor (m in all) { include m }",
                ":a@a :b@b",
            ),
            (
                "String[] all = ['a', 'b']\nfor (m in all) { include m }",
                ":a@a :b@b",
            ),
            ("'a,b'.split(',').each { include it }", ":a@a :b@b"),
            ("'a b'.tokenize().each { include it }", ":a@a :b@b"),
            ("(1..2).each { include \"m$it\" }", ":m1@m1 :m2@m2"),
            (
                "['a', 'b'].collect { \"x-$it\" }.each { include it }",
                ":x-a@x-a :x-b@x-b",
            ),
            (
                "['a', 'b'].findAll { it != 'a' }.each { include it }",
                ":b@b",
            ),
            ("(['a'] + ['b']).toList().each { include it }", ":a@a :b@b"),
            ("['a', 'b'].toSet().sort().each { include it }", ":a@a :b@b"),
            ("include(*['a', 'b'])", ":a@a :b@b"),
            ("include(['a', 'b'] as String[])", ":a@a :b@b"),
            ("def all = ['a', 'b']\ninclude all as String[]", ":a@a :b@b"),
            (
                "def all = ['a', 'b']\ninclude all.toArray(new String[0])",
                ":a@a :b@b",
            ),
            ("def all = ['a', 'b']\ninclude(*all)", ":a@a :b@b"),
            ("[].each { include it }\ninclude 'a'", ":a@a"),
            ("[:].each { include it.key }\ninclude 'a'", ":a@a"),
            // Loops over a map.
            (
                "[a: 'x/1', 'b': 'x/2'].each { k, v -> include k; project(\":$k\").projectDir = file(v) }",
                ":a@x/1 :b@x/2",
            ),
            (
                "[a: 'x/1'].each { include it.key; project(\":${it.key}\").projectDir = file(it.value) }",
                ":a@x/1",
            ),
            (
                "def of = [a: 'x/1']\nfor (e in of) { include e.key; project(':' + e.key).projectDir = file(e.value + 'n') }",
                ":a@x/1n",
            ),
            // What is done with the name.
            (
                "['a:b'].each { include it; project(\":$it\").projectDir = file(it.replace(':', '-')) }",
                ":a@a :a:b@a-b",
            ),
            ("['A'].each { include it.toLowerCase() }", ":a@a"),
            (
                "['a'].each { include(\"${it}-${it.toUpperCase()}\") }",
                ":a-A@a-A",
            ),
            (
                "['a'].each { def d = \"m/$it\"; include it; project(\":$it\").projectDir = file(d) }",
                ":a@m/a",
            ),
            // Conditions on it.
            (
                "['a', 'b'].each { include it; if (it == 'a') { project(\":$it\").projectDir = file('x') } else { project(\":$it\").projectDir = file('y') } }",
                ":a@x :b@y",
            ),
            ("['a', 'b'].each { if (it != 'a') include it }", ":b@b"),
            ("['a', 'b'].each { if (!(it == 'a')) include it }", ":b@b"),
            (
                "['xa', 'b'].each { if (it.startsWith('x')) include it }",
                ":xa@xa",
            ),
            (
                "['ax', 'b'].each { if (it.endsWith('x')) include it }",
                ":ax@ax",
            ),
            (
                "['axa', 'b'].each { if (it.contains('x')) include it }",
                ":axa@axa",
            ),
            (
                "['a', 'b', 'c'].each { if (it == 'b') return\n include it }",
                ":a@a :c@c",
            ),
            (
                "for (m in ['a', 'b', 'c']) { if (m == 'b') continue\n include m }",
                ":a@a :c@c",
            ),
            (
                "for (m in ['a', 'b', 'c']) { if (m == 'b') { continue }\n include m }",
                ":a@a :c@c",
            ),
            ("if (true) ['a', 'b'].each { include it }", ":a@a :b@b"),
            ("if (false) { include 'a' } else include 'b'", ":b@b"),
            // One loop in another, and a closure with an `it` of its own.
            (
                "['a', 'b'].each { x -> ['1', '2'].each { include \"$x$it\" } }",
                ":a1@a1 :a2@a2 :b1@b1 :b2@b2",
            ),
            (
                "['a'].each { include it; project(\":$it\").with { it.name = 'z' } }",
                ":z@a",
            ),
            // Functions.
            (
                "def mod(n, d) { include n; project(\":$n\").projectDir = file(d) }\nmod('a', 'x')\nmod 'b', 'y'",
                ":a@x :b@y",
            ),
            (
                "void mod(String n, String d = 'x') {\n include(n)\n project(\":$n\").projectDir = file(d)\n}\nmod('a')",
                ":a@x",
            ),
            (
                "def mod = { n -> include n }\nmod('a')\nmod('b')",
                ":a@a :b@b",
            ),
            (
                "def nm(p) { p.name = 'q-' + p.name }\ninclude 'a', 'b'\nnm(project(':a'))",
                ":q-a@a :b@b",
            ),
            (
                "def nm(p) { p.name = \"q-${p.name}\" }\ninclude 'a', 'b'\nif (true) nm(project(':a'))",
                ":q-a@a :b@b",
            ),
            (
                "def mod(n) { include n }\n['a', 'b'].each { mod(it) }",
                ":a@a :b@b",
            ),
            ("def none() { include 'a' }\nnone()", ":a@a"),
            // Variables.
            (
                "def n = 'a'\ninclude n\ninclude \"${n}-x\"",
                ":a@a :a-x@a-x",
            ),
            (
                "include 'a'\ndef p = project(':a')\np.projectDir = file('x')\np.name = 'z'",
                ":z@x",
            ),
            (
                "include 'a'\ndef r = rootProject\nr.children.each { it.name = 'z-' + it.name }",
                ":z-a@a",
            ),
            // Said at the end, wherever it stands.
            (
                "gradle.settingsEvaluated { project(':a').projectDir = file('x') }\ninclude 'a'",
                ":a@x",
            ),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        for (settings, want) in [
            (
                "listOf(\"a\", \"b\").forEach { include(\"x-$it\") }",
                ":x-a@x-a :x-b@x-b",
            ),
            ("setOf(\"a\").forEach { m -> include(m) }", ":a@a"),
            ("arrayOf(\"a\").forEach { include(it) }", ":a@a"),
            ("for (m in listOf(\"a\", \"b\")) include(m)", ":a@a :b@b"),
            ("for (i in 1..2) { include(\"m$i\") }", ":m1@m1 :m2@m2"),
            (
                "val all: List<String> = listOf(\"a\", \"b\")\nall.forEach { include(it) }",
                ":a@a :b@b",
            ),
            (
                "val all = listOf(\"a\", \"b\")\ninclude(*all.toTypedArray())",
                ":a@a :b@b",
            ),
            ("listOf(\"a\", \"b\").forEach(::include)", ":a@a :b@b"),
            (
                "listOf(\"a\").map { \"x-$it\" }.forEach { include(it) }",
                ":x-a@x-a",
            ),
            (
                "listOf(\"a\", \"b\").filter { it == \"a\" }.forEach { include(it) }",
                ":a@a",
            ),
            (
                "mapOf(\"a\" to \"x/1\").forEach { (n, d) -> include(n); project(\":$n\").projectDir = file(d) }",
                ":a@x/1",
            ),
            (
                "for ((n, d) in mapOf(\"a\" to \"x/1\")) { include(n); project(\":$n\").projectDir = file(d) }",
                ":a@x/1",
            ),
            (
                "fun mod(n: String, d: String = \"x\") { include(n); project(\":$n\").projectDir = file(d) }\nmod(\"a\")\nmod(\"b\", d = \"y\")\nmod(d = \"z\", n = \"c\")",
                ":a@x :b@y :c@z",
            ),
            (
                "listOf(\"a\").forEach { include(it); project(\":$it\").apply { name = \"q-$it\" } }",
                ":q-a@a",
            ),
            (
                "listOf(\"p.a\").forEach { include(it.removePrefix(\"p.\")) }\nlistOf(\"b.s\").forEach { include(it.removeSuffix(\".s\")) }",
                ":a@a :b@b",
            ),
            (
                "listOf(\"x:a\").forEach { include(it.substringAfterLast(\":\")); include(it.substringBeforeLast(\":\")) }",
                ":a@a :x@x",
            ),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// What is not written out stays open, and leaves alone what is.
    #[test]
    fn settings_that_are_not_read_leave_open_what_they_can_change() {
        let mut bad = Vec::new();
        for (settings, want) in [
            // A list that is changed, or not known.
            (
                "def all = ['a']\nall << 'b'\nall.each { include it }",
                ":a@a :b@b",
            ),
            ("def all = ['a']\nall = x\nall.each { include it }", ""),
            ("def n = 'a'\nn += 'b'\ninclude n", ":ab@ab"),
            ("def n = 'a'\nn = 'b'\ninclude n", ":b@b"),
            ("['a', x].each { include it }", ":a@a"),
            (
                "['a', 'b'].findAll { x(it) }.each { include it }",
                ":a@a :b@b",
            ),
            ("include(*x)", ""),
            // The value is another one behind the condition.
            (
                "include 'a', 'b'\n['a', 'b'].each { if (x) return\n project(\":$it\").projectDir = file('y') }",
                ":a@y|a :b@y|b",
            ),
            (
                "include 'a', 'b'\n['a'].each { if (x) project(\":$it\").projectDir = file('y') }",
                ":a@y|a :b@b",
            ),
            (
                "include 'a', 'b'\nx.each { project(\":$it\").projectDir = file(\"y/$it\") }",
                ":a@y? :b@y?",
            ),
            // One that is included by the same words is another one.
            (
                "include 'a', 'b'\nx.each { include it; project(\":$it\").projectDir = file(\"y/$it\") }",
                ":a@a :b@b",
            ),
            (
                "include 'a', 'b'\nx.each { include it.name; project(\":$it.name\").name = 'z' }",
                ":a@a :b@b",
            ),
            (
                "include 'a'\ninclude \"m-$x\"\nproject(\":m-$x\").projectDir = y",
                ":a@a",
            ),
            // A function that is called in itself, or handed on, or left early.
            (
                "def f(p) { p.children.each { f(it) }\n p.name = 'z' }\ninclude 'a'\nf(project(':a'))",
                ":z@a",
            ),
            (
                "def f(p) { if (x) return\n p.name = 'z' }\ninclude 'a'\nf(project(':a'))",
                "?@a",
            ),
            (
                "def f(p) { p.name = 'z' }\ninclude 'a'\ndef g = f(project(':a'))",
                ":z@a",
            ),
            (
                "def f(p) { p.name = 'z' }\ndef f(p, q) { p.name = q }\ninclude 'a'\nf(project(':a'))",
                ":z@a",
            ),
            // Defined above of what it changes.
            (
                "def f(p) { p.projectDir = file('x') }\ninclude 'a'\nrootProject.children.each { f(it) }",
                ":a@x",
            ),
            (
                "def f(p) { p.projectDir = file('x') }\ninclude 'a'\ny.each { f(it) }",
                ":a@x?",
            ),
            (
                "gradle.projectsLoaded { it.rootProject.children.each { p -> p.name = 'z' } }\ninclude 'a'",
                ":a@a",
            ),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        // What is open is so behind it too.
        let of = projects(
            "include 'a'\ninclude \"m-$x\"\nproject(\":m-$x\").projectDir = file(\"y/$x\")",
            false,
        );
        assert_eq!(of.of("a", ":a"), Found::One(&of.all[0]));
        assert_eq!(of.of("y/b", ":y:b"), Found::Unknown);
        assert_eq!(of.of("m-b", ":m-b"), Found::Unknown);
        assert_eq!(of.of("n", ":n"), Found::Folder);
        assert!(of.may_include(":m-b") && !of.may_include(":n"));
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Loops over the children of a project go by the name of each. By Gradle
    /// 7.6, 8.14 and 9.2.
    #[test]
    fn each_child_gets_what_a_loop_gives_it() {
        let mut bad = Vec::new();
        for (settings, want) in [
            (
                "include 'a', 'b'\nrootProject.children.each { it.projectDir = file(\"mods/$it.name\") }",
                ":a@mods/a :b@mods/b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { p -> p.projectDir = new File(rootDir, 'm-' + p.name) }",
                ":a@m-a :b@m-b",
            ),
            (
                "include 'a', 'b'\nfor (p in rootProject.children) { p.name = \"${p.name}-x\" }",
                ":a-x@a :b-x@b",
            ),
            (
                "include 'a', 'b'\nfor (p in rootProject.children) p.name = 'x-' + p.name",
                ":x-a@a :x-b@b",
            ),
            (
                "include 'a', 'b'\nsettings.rootProject.children.each { ProjectDescriptor p -> p.setName('x-' + p.name) }",
                ":x-a@a :x-b@b",
            ),
            // Only those right below it, and what is included before.
            (
                "include 'a:b'\nrootProject.children.each { it.name = 'x-' + it.name }",
                ":x-a@a :a:b@a/b",
            ),
            (
                "include 'a:b'\nproject(':a').children.each { it.name = 'x-' + it.name }",
                ":a@a :a:x-b@a/b",
            ),
            (
                "include 'a'\nrootProject.children.each { it.name = 'x-' + it.name }\ninclude 'b'",
                ":x-a@a :b@b",
            ),
            (
                "include 'a'\nrootProject.children.each { it.name = 'x-' + it.name }\nproject(':x-a').projectDir = file('y')",
                ":x-a@y",
            ),
            (
                "include 'a'\nrootProject.children.each { project(\":$it.name\").projectDir = file('y') }",
                ":a@y",
            ),
            // Some of them.
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') it.projectDir = file('x') }",
                ":a@x :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name != 'a') { it.projectDir = file('x') } }",
                ":a@a :b@x",
            ),
            (
                "include 'a', 'b'\nrootProject.children.findAll { it.name == 'a' }.each { it.name = 'z' }",
                ":z@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.findAll { p -> p.name != 'a' }.each { it.name = 'z' }",
                ":a@a :z@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.find { it.name == 'a' }.projectDir = file('x')",
                ":a@x :b@b",
            ),
            // What decides on it is not read.
            (
                "include 'a', 'b'\nrootProject.children.each { if (y) it.projectDir = file('x') }",
                ":a@x|a :b@x|b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (y) return\n it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (y) return\n if (it.name == 'a') it.name = 'z' }",
                "?@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a' && y) it.name = 'z' }",
                "?@a :b@b",
            ),
            (
                "include 'a', 'b'\nif (y) rootProject.children.each { it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.findAll { y }.each { it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { it.projectDir = file(\"m/${it.name}/$y\") }",
                ":a@m/a? :b@m/b?",
            ),
            // One whose name is not known may be meant.
            (
                "include 'a', 'b'\nproject(':a').name = y\nrootProject.children.each { if (it.name == 'z') it.projectDir = file('x') }",
                "?@x|a :b@b",
            ),
            (
                "include 'a', 'b'\nproject(':a').name = y\nrootProject.children.each { it.name = 'z-' + it.name }",
                "?@a :z-b@b",
            ),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        for (settings, want) in [
            (
                "include(\"a\")\nrootProject.children.forEach { it.name = \"x-${it.name}\" }",
                ":x-a@a",
            ),
            (
                "include(\"a\")\nrootProject.children.forEach { p -> p.projectDir = File(rootDir, \"m/${p.name}\") }",
                ":a@m/a",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.first { it.name == \"a\" }.name = \"z\"",
                ":z@a :b@b",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.filter { it.name == \"a\" }.forEach { it.name = \"z\" }",
                ":z@a :b@b",
            ),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Scripts that settings apply are read where they are applied, and a file
    /// counts from the folder of the script. By Gradle 7.6, 8.14 and 9.2.
    #[test]
    fn a_script_that_is_applied_counts_at_its_place() {
        let mut bad = Vec::new();
        let includes = ("inc.gradle", "include 'a', 'b'");
        let moves = (
            "inc.gradle",
            "rootProject.children.each { it.projectDir = new File(rootDir, \"mods/$it.name\") }",
        );
        for (settings, applied, want) in [
            (
                "apply from: 'inc.gradle'\nrootProject.children.each { it.projectDir = file(\"mods/$it.name\") }",
                &[includes][..],
                ":a@mods/a :b@mods/b",
            ),
            (
                "include 'a'\napply from: 'inc.gradle'\ninclude 'c'",
                &[moves],
                ":a@mods/a :c@c",
            ),
            ("apply from: file('inc.gradle')", &[includes], ":a@a :b@b"),
            (
                "apply from: \"$rootDir/inc.gradle\"",
                &[includes],
                ":a@a :b@b",
            ),
            ("apply { from 'inc.gradle' }", &[includes], ":a@a :b@b"),
            ("apply(from: 'inc.gradle')", &[includes], ":a@a :b@b"),
            ("apply(from: 'inc.gradle', to: x)", &[includes], ":a@a :b@b"),
            (
                "apply from: new File(rootDir, 'inc.gradle')",
                &[includes],
                ":a@a :b@b",
            ),
            (
                "apply(from: new File(rootDir, 'inc.gradle'), to: x)",
                &[includes],
                ":a@a :b@b",
            ),
            (
                "['inc'].each { apply from: \"${it}.gradle\" }",
                &[includes],
                ":a@a :b@b",
            ),
            // The folder of the script, and that of the settings.
            (
                "apply from: 'g/i.gradle'",
                &[(
                    "g/i.gradle",
                    "include 'a', 'b', 'c'\nproject(':a').projectDir = file('x')\nproject(':b').projectDir = new File('x')\nproject(':c').projectDir = file(\"$rootDir/y\")",
                )],
                ":a@g/x :b@x :c@y",
            ),
            (
                "apply from: 'g/i.gradle'",
                &[
                    ("g/i.gradle", "apply from: 'j.gradle'"),
                    ("g/j.gradle", "include 'a'"),
                ],
                ":a@a",
            ),
            (
                "apply from: 'g/i.gradle'",
                &[(
                    "g/i.gradle",
                    "include 'a'\nrootProject.children.each { it.projectDir = file(\"x/$it.name\") }",
                )],
                ":a@g/x/a",
            ),
            // One that is not found, or that applies itself.
            (
                "include 'a'\napply from: 'no.gradle'\ninclude 'b'",
                &[includes],
                "?@? :b@b",
            ),
            (
                "include 'a'\napply from: x\ninclude 'b'",
                &[includes],
                "?@? :b@b",
            ),
            (
                "apply from: 'inc.gradle'",
                &[("inc.gradle", "include 'a'\napply from: 'inc.gradle'")],
                "?@?",
            ),
            // Under a condition.
            (
                "include 'c'\nif (x) apply from: 'inc.gradle'",
                &[includes],
                ":c@c :a@a :b@b",
            ),
            (
                "include 'a'\nif (x) { apply from: 'inc.gradle' }",
                &[moves],
                ":a@mods/a|a",
            ),
            (
                "include 'a', 'b'\nif (x) { apply from: 'inc.gradle' }",
                &[(
                    "inc.gradle",
                    "include 'c'\nproject(':c').projectDir = file('x')\nproject(':a').projectDir = file('y')\nproject(':b').name = 'z'",
                )],
                ":a@y|a ?@b :c@x",
            ),
            // That is for projects, and says nothing of the settings.
            (
                "include 'a'\ngradle.allprojects { apply from: 'no.gradle' }",
                &[],
                ":a@a",
            ),
            ("include 'a'\napply plugin: 'x'", &[], ":a@a"),
        ] {
            differ(&mut bad, settings, all_with(settings, false, applied), want);
        }
        let kotlin = [(
            "inc.gradle.kts",
            "include(\"a\")\nproject(\":a\").projectDir = file(\"x\")",
        )];
        assert_eq!(
            all_with("apply(from = \"inc.gradle.kts\")", true, &kotlin),
            ":a@x"
        );
        // Its name for the root project counts too, and is not known under a
        // condition.
        let root = |settings: &str| {
            let get = |_: &str| {
                Some(Rc::new(layout(
                    &lex("rootProject.name = 'z'", false, 8),
                    false,
                )))
            };
            let of = read(&lex(settings, false, 8), false, &BTreeSet::new(), &get);
            (of.root.clone(), of.root_unread)
        };
        assert_eq!(root("apply from: 'x'"), (Some("z".to_string()), false));
        assert_eq!(root("if (y) apply from: 'x'"), (None, true));
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Each folder of a folder can be a project. By Gradle 7.6, 8.14 and 9.2.
    #[test]
    fn the_folders_of_a_folder_are_projects() {
        let mut bad = Vec::new();
        let folders = ["scan/a", "scan/b", "scan/b/c", "scanned", "other"];
        let folders: BTreeSet<String> = folders.iter().map(|f| (*f).to_string()).collect();
        let of = |settings: &str, kotlin: bool| {
            read(&lex(settings, kotlin, 8), kotlin, &folders, &|_| None)
        };
        for (settings, want) in [
            (
                "file('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@scan/a :b@scan/b",
            ),
            (
                "file('scan').eachDir { d -> include \"x-${d.name}\"\n project(\":x-${d.name}\").projectDir = d }",
                ":x-a@scan/a :x-b@scan/b",
            ),
            (
                "new File(rootDir, 'scan').listFiles().each { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@scan/a :b@scan/b",
            ),
            (
                "for (d in file('scan').listFiles()) { include d.name; project(\":$d.name\").projectDir = d }",
                ":a@scan/a :b@scan/b",
            ),
            // One that is named in plain text too.
            (
                "include 'a'\nfile('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@scan/a :b@scan/b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = y\nfile('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@scan/a :b@scan/b",
            ),
            // It is included elsewhere.
            (
                "include 'q'\nfile('scan').eachDir { project(\":$it.name\").projectDir = it }",
                ":q@scan/? :a@? :b@?",
            ),
            // The name is not that of the folder.
            (
                "file('scan').eachDir { include x(it); project(\":\" + x(it)).projectDir = it }",
                "",
            ),
        ] {
            differ(&mut bad, settings, texts(&of(settings, false)), want);
        }
        let kotlin = "file(\"scan\").listFiles()!!.forEach { include(it.name); project(\":${it.name}\").projectDir = it }";
        assert_eq!(texts(&of(kotlin, true)), ":a@scan/a :b@scan/b");
        // Where others are it is known how their folders start.
        let some = of(
            "file('scan').eachDir { include x(it); project(\":\" + x(it)).projectDir = it }",
            false,
        );
        assert_eq!(some.of("scan/a", ":scan:a"), Found::Unknown);
        assert_eq!(some.of("a", ":a"), Found::Unknown);
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// What is close to a form that is followed, and says something else. Those
    /// that Gradle runs are by 7.6, 8.14 and 9.2.
    #[test]
    fn what_looks_like_a_known_form_is_told_from_it() {
        let mut bad = Vec::new();
        for (settings, want) in [
            // Loops over projects in one another.
            (
                "include 'a'\nrootProject.children.each { x { p -> it.name = 'z' } }",
                "?@?",
            ),
            (
                "include 'a', 'b'\nif (y)\n rootProject.children.each { if (it.name == 'a') { it.name = 'z' } }",
                "?@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (y)\n if (it.name == 'a') { it.name = 'z' } }",
                "?@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') { if (y) return\n it.name = 'z' } }",
                "?@a :b@b",
            ),
            (
                "include 'a'\nrootProject.children.each { it.name = 'z-' + it.parent.name }",
                "?@a",
            ),
            // The `+` in brackets is not one of the text.
            (
                "include 'a'\nproject(':a').projectDir = file('x/' + y('b') + '/../z')",
                "?@? :a@?",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(y('b' + 'c') + '/x')",
                "?@? :a@?",
            ),
            ("include 'a'\nit.with { it.with { it.name = 'z' } }", "?@a"),
            (
                "include 'a'\nproject(':a').with { it.with { it.name = 'z' } }",
                ":z@a",
            ),
            ("include \"a\\$b\"", ":a$b@a$b"),
            ("include ''", ""),
            (
                "include 'a'\nproject(':a').projectDir = file('x/' + y('a', v + '../c' + w))",
                "?@? :a@x?",
            ),
            (
                "include 'a'\nrootProject.children.each { p -> p.with { p.name = 'z' } }",
                ":z@a",
            ),
            // A closure that is kept can be run on any of them.
            (
                "include 'a'\ndef f = { name = 'z' }\nproject(':a').with(f)",
                ":z@a",
            ),
            // Beside one that is not included in the loop.
            (
                "include 'a'\nx.each { project(\":$it\").projectDir = file(\"m/$it\") }",
                ":a@m?",
            ),
            // When the settings are read, and surely.
            (
                "include 'a'\nif (y) gradle.settingsEvaluated { project(':a').name = 'z' }",
                "?@a",
            ),
            (
                "if (y) { }\ngradle.settingsEvaluated { project(':a').name = 'z' }\ninclude 'a'",
                ":z@a",
            ),
            (
                "settings.gradle.projectsLoaded { it.rootProject.children.each { p -> p.name = 'z' } }\ninclude 'a'",
                ":a@a",
            ),
            // Statements and classes are no functions.
            (
                "include 'a'\nif (y) { x() }\nelse if (v) { project(':a').name = 'q' }\nif (w) { x() }",
                "?@? ?@?",
            ),
            (
                "include 'a'\nnew x(y) { z { project(':a').name = 'q' } }",
                "?@?",
            ),
            ("private void mod(String n) { include n }\nmod('a')", ":a@a"),
            (
                "private static def mod(n) { project(\":$n\").name = 'z' }\ninclude 'a'\nmod('a')",
                ":z@a",
            ),
            // A script can have its own `include` and `project`.
            (
                "def include(x) { settings.include(\"m-$x\") }\ninclude 'a'",
                ":m-a@m-a",
            ),
            // Texts that only look like what is known.
            ("'a.b'.split('.').each { include it }", ""),
            ("'ab'.split('').each { include it }", ""),
            ("[\"$y\": 'x'].each { k, v -> include k }", ""),
            ("['a'].each { include 'x$it' }", ":x$it@x$it"),
            ("['ab'].each { include it.replace('a', 'b', 'c') }", ""),
            ("include 'x' + 'b'.toUpperCase()", ":xB@xB"),
            ("['a'].each { include \"$it.1\" }", ":a.1@a.1"),
            (
                "['a', 'b'].each { include 'return'\n if (it == 'a') return\n include it }",
                ":return@return :b@b",
            ),
            (
                "['a', 'b'].each { include 'x'; x { return }\n include it }",
                "?@? ?@? ?@? :b@b",
            ),
            // What is given another value, or handed to something that can.
            ("['a'].each { m -> m = 'b'; include m }", ":b@b"),
            ("['a'].each { m -> m += 'b'; include m }", ":ab@ab"),
            ("def a = 'x'\ndef b = 'y'\nb = 'z'\ninclude a", ":x@x"),
            ("def a = 'x'\ndef b = 'y'\nb += 'z'\ninclude a", ":x@x"),
            ("def a = 'x'\ny.a = 'z'\ninclude a", ":x@x"),
            ("def all = ['a']\nx(all)\nall.each { include it }", ""),
            (
                "def all = ['a']\ndef more = all\nall.each { include it }",
                ":a@a",
            ),
            // The name is that of the function in a text alone.
            (
                "def mod(n) { include n; project(\":$n\").name = 'z' }\nmod('a')\nx '$mod'",
                "?@?",
            ),
            (
                "def mod(n) { include n; project(\":$n\").name = 'z' }\nmod('a')\nx \"${mod(y)}\"",
                "?@?",
            ),
            ("def mod(n) { include n }\nmod('a', 'b')", ""),
            ("if (!false) include 'a'", ":a@a"),
            ("if (!(false)) include 'a'", ":a@a"),
            (
                "if (!false == y) include 'a'\nproject(':a').name = 'z'",
                ":z@a",
            ),
            ("include 'a'\nif (!y) { project(':a').name = 'z' }", "?@a"),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        for (settings, want) in [
            (
                "include(\"a\")\nproject(\":a\").apply { val name = \"x\" }",
                ":a@a",
            ),
            (
                "include(\"a\")\nval name = \"x\"\nproject(\":a\").apply { name = \"y\" }",
                ":y@a",
            ),
            ("listOf(\"a\").forEach { m: String -> include(m) }", ":a@a"),
            ("mapOf(n to \"x\").forEach { (k, d) -> include(k) }", ""),
            ("listOf(\"b\").forEach(::includeFlat)", ":b@outside"),
            (
                "listOf(\"a\").forEach { m -> val m = \"b\"\n include(m) }",
                ":b@b",
            ),
            (
                "fun mod(n: String) { include(n); project(\":$n\").name = \"z\" }\nmod(\"mod\")",
                ":z@mod",
            ),
            (
                "listOf(\"a\").forEach { m -> val m: String = \"b\"\n include(m) }",
                ":b@b",
            ),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        // Loops over projects are followed only so deep.
        let deep = |n: usize| {
            let (open, close) = ("rootProject.children.each {\n".repeat(n), "}".repeat(n));
            all(&format!("include 'a'\n{open} it.name = 'z' {close}"), false)
        };
        assert_eq!(
            (deep(MAX_APPLIED + 4).as_str(), deep(60).as_str()),
            (":z@a", "?@?")
        );
        // What a call that is not on the list gets, it can hand to anything.
        let of = projects(
            "include 'a'\nrootProject.name = 'r'\nrootProject.children.each { p -> x { p.name = 'z' } }",
            false,
        );
        assert_eq!((of.root.as_deref(), of.root_unread), (None, true));
        // Names that are not known leave open only what they can be.
        let of = projects("include 'a'\nproject(':a').name = y\ninclude 'b'", false);
        assert_eq!(of.of("c", ":c"), Found::Folder);
        let of = projects("include 'a'\nproject(':b').name = 'c'", false);
        assert_eq!(of.of("d", ":d"), Found::Folder);
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Each token of a form counts: with another one in its place the script does
    /// not say the same any more. Listed are those that make no difference.
    #[test]
    fn each_token_of_a_form_counts() {
        let folders: BTreeSet<String> = ["scan/a".to_string()].into();
        let say = |toks: &[Tok], kotlin: bool| {
            let get = |path: &str| {
                let text = if path == "i.gradle" {
                    "include 'b'"
                } else {
                    ""
                };
                Some(Rc::new(layout(&lex(text, false, 8), false)))
            };
            let of = read(toks, kotlin, &folders, &get);
            (texts(&of), of.root.clone(), of.root_unread)
        };
        let mut bad = Vec::new();
        for (kotlin, settings, want) in [
            (false, "include 'a'\nproject(':a').name = 'z'", ""),
            (
                false,
                "include 'a'\nproject(':a').projectDir = file('x')",
                "",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = new File(rootDir, 'x')",
                "",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = new File(rootProject.projectDir, 'x')",
                "",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = 'x' as File",
                "",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = rootDir.resolve('x')",
                "",
            ),
            (false, "include 'a'\nproject(':a').setName('z')", ""),
            (false, "getRootProject().name = 'a'", ""),
            (false, "rootProject.name = 'a'", ""),
            (false, "settings.rootProject.name = 'a'", ""),
            (
                false,
                "include 'a'\nproject(':a').with { it.name = 'z' }",
                "",
            ),
            (
                false,
                "include 'a'\nproject(':a').with { p -> p.name = 'z' }",
                "",
            ),
            (
                false,
                "include 'a'\nwith(project(':a')) { name = 'z' }",
                "a1 with2 (3 project4 (5 :a6 )7 )8 {9 name10 =11 z12 }13",
            ),
            (
                false,
                "include 'a:b'\nproject(':a').children.each { it.name = 'z-' + it.name }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.each { it.name = 'z-' + it.name }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.each { p -> p.name = \"z-${p.name}\" }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nfor (p in rootProject.children) { p.name = 'z-' + p.name }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.findAll { it.name == 'a' }.each { it.name = 'z' }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.findAll { q -> q.name != 'a' }.each { it.name = 'z' }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.find { it.name == 'a' }.name = 'z'",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') { it.name = 'z' } }",
                "",
            ),
            (
                false,
                "file('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                "",
            ),
            (
                false,
                "for (d in file('scan').listFiles()) { include d.name; project(\":$d.name\").projectDir = d }",
                "",
            ),
            (
                false,
                "new File(rootDir, 'scan').listFiles().each { d -> include d.name; project(\":$d.name\").projectDir = d }",
                "",
            ),
            (false, "apply from: 'i.gradle'", ""),
            (false, "apply(from: 'i.gradle')", ""),
            (false, "apply { from('i.gradle') }", ""),
            (false, "apply from: file('i.gradle')", ""),
            (false, "['a', 'b'].each { include it }", ""),
            (false, "['a', 'b'].each { m -> include m }", ""),
            (false, "(['a', 'b'] as Set).each { include it }", ""),
            (false, "include(['a', 'b'] as String[])", ""),
            (false, "include(*['a', 'b'])", ""),
            (false, "includeFlat(*['a', 'b'])", ""),
            (false, "for (m in ['a', 'b']) { include m }", ""),
            (false, "for (m in ['a', 'b']) include m", ""),
            (false, "'a,b'.split(',').each { include it }", ""),
            (false, "'a b'.tokenize().each { include it }", ""),
            (false, "(1..2).each { include \"m$it\" }", ""),
            (
                false,
                "['a', 'b'].collect { 'x' + it }.each { include it }",
                "",
            ),
            (
                false,
                "['a', 'b'].findAll { it == 'a' }.each { include it }",
                "b3",
            ),
            (false, "(['a'] + ['b']).toList().each { include it }", ""),
            (
                false,
                "[a: 'x'].each { k, v -> include k; project(\":$k\").projectDir = file(v) }",
                "k14",
            ),
            (
                false,
                "[a: 'x'].each { include it.key; project(\":${it.key}\").projectDir = file(it.value) }",
                "it9 .10 key11",
            ),
            (false, "['a:b'].each { include it.replace(':', '-') }", ""),
            (false, "['A'].each { include it.toLowerCase() }", ""),
            (false, "['a', 'b'].each { if (it == 'a') include it }", "b3"),
            (
                false,
                "['a', 'b'].each { if (it != 'a') { include it } }",
                "",
            ),
            (
                false,
                "['a', 'b'].each { if (!(it == 'a')) include it }",
                "",
            ),
            (
                false,
                "['a', 'b'].each { if (it.startsWith('a')) include it else include it + 'x' }",
                "",
            ),
            (
                false,
                "['a', 'b'].each { if (it == 'a') return\n include it }",
                "",
            ),
            (
                false,
                "def f(n, d = 'x') { include n; project(\":$n\").projectDir = file(d) }\nf('a')\nf('b', 'y')",
                "n11",
            ),
            (false, "def f = { n -> include n }\nf('a')", ""),
            (false, "def n = 'a'\ninclude n", ""),
            (false, "def all = ['a', 'b']\nall.each { include it }", ""),
            (false, "def all = ['a', 'b']\ninclude(*all)", ""),
            (
                false,
                "def all = ['a', 'b']\nfor (m in all) { include m }",
                "",
            ),
            (
                false,
                "include 'a'\ndef p = project(':a')\np.name = 'z'",
                "",
            ),
            (
                false,
                "gradle.settingsEvaluated { project(':a').name = 'z' }\ninclude 'a'",
                "",
            ),
            (true, "listOf(\"a\", \"b\").forEach { include(it) }", ""),
            (true, "listOf(\"a\", \"b\").forEach(::include)", ""),
            (
                true,
                "listOf(\"p.a\").forEach { include(it.removePrefix(\"p.\")) }",
                "",
            ),
            (
                true,
                "mapOf(\"a\" to \"x\").forEach { (n, d) -> include(n); project(\":$n\").projectDir = file(d) }",
                "n18",
            ),
            (
                true,
                "for ((n, d) in mapOf(\"a\" to \"x\")) { include(n); project(\":$n\").projectDir = file(d) }",
                "n18",
            ),
            (
                true,
                "fun f(n: String, d: String = \"x\") { include(n); project(\":$n\").projectDir = file(d) }\nf(\"a\")\nf(d = \"y\", n = \"b\")",
                "String5 String9 n16",
            ),
            (
                true,
                "val all: List<String> = listOf(\"a\", \"b\")\nall.forEach { include(it) }",
                "List3 String5",
            ),
            (
                true,
                "val all = listOf(\"a\", \"b\")\ninclude(*all.toTypedArray())",
                "",
            ),
            (true, "include(\"a\")\nproject(\":a\")!!.name = \"z\"", ""),
            (true, "apply(from = \"i.gradle\")", ""),
        ] {
            let toks = lex(settings, kotlin, 8);
            let is = say(&toks, kotlin);
            let mut same = Vec::new();
            for (k, t) in toks.iter().enumerate() {
                let mut toks = toks.clone();
                let text = if t.kind == Kind::Punct { "%" } else { "zz" };
                toks[k] = Tok {
                    text: text.to_string(),
                    interp: false,
                    ..t.clone()
                };
                if say(&toks, kotlin) == is {
                    same.push(format!("{}{k}", t.text));
                }
            }
            differ(&mut bad, settings, same.join(" "), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// The script of a project can have another name. By Gradle 7.6, 8.14 and
    /// 9.2.
    #[test]
    fn settings_name_the_script_of_a_project() {
        let mut bad = Vec::new();
        let scripts = |settings: &str| {
            let of = projects(settings, false).all;
            let of = of.iter().map(|one| one.script.clone().unwrap_or_default());
            of.collect::<Vec<_>>().join(" ")
        };
        for (settings, want) in [
            (
                "include 'a', 'b'\nproject(':a').buildFileName = 'x.gradle'",
                "x.gradle ",
            ),
            (
                "include 'a', 'b'\nproject(':a').setBuildFileName('x.gradle')",
                "x.gradle ",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { it.buildFileName = \"${it.name}.gradle\" }",
                "a.gradle b.gradle",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') it.buildFileName = 'x.gradle' }",
                "x.gradle ",
            ),
            (
                "include 'a'\nif (x) project(':a').buildFileName = 'x.gradle'",
                "",
            ),
            ("include 'a'\nproject(':a').buildFileName = x", ""),
        ] {
            differ(&mut bad, settings, scripts(settings), want);
        }
        assert!(
            !layout(
                &lex("include 'a'\nproject(':a').buildFileName = 'x'", false, 8),
                false
            )
            .changes()
        );
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// The name of the root project, and whether one is given that is not read.
    #[test]
    fn settings_name_the_root_project() {
        for (settings, want) in [
            ("rootProject.name = 'a'", (Some("a"), false)),
            (
                "rootProject.name = 'a'\nrootProject.name = 'b'",
                (Some("b"), false),
            ),
            ("getRootProject().name = 'a'", (Some("a"), false)),
            ("rootProject.name = a", (None, true)),
            ("if (x) rootProject.name = 'a'", (None, true)),
            ("x.name = 'a'", (None, true)),
            ("include 'a'\nproject(\":$x\").name = 'a'", (None, false)),
            ("include 'a'", (None, false)),
            (
                "rootProject.name = 'a'\nfor (p in rootProject.children) p.name = 'z'",
                (Some("a"), false),
            ),
            (
                "rootProject.name = 'a'\nrootProject.children.each { p ->\n if (x) {\n p.name = 'z'\n }\n}",
                (Some("a"), false),
            ),
        ] {
            let of = projects(settings, false);
            assert_eq!((of.root.as_deref(), of.root_unread), want, "{settings}");
        }
    }

    /// Which project the script of a folder is of: `=` for the one that the
    /// folder names, `?` where that is not known.
    #[test]
    fn a_folder_has_the_project_that_the_settings_put_there() {
        let of = |settings: &str, dir: &str| {
            let path = format!(":{}", dir.replace('/', ":"));
            match projects(settings, false).of(dir, &path) {
                Found::One(one) => one.at.clone().unwrap_or_default(),
                Found::Folder => "=".to_string(),
                Found::Unknown => "?".to_string(),
            }
        };
        let moved = "include 'a', 'b'\nproject(':a').projectDir = file('x')\n";
        let starts = "include 'b'\nproject(\":a-$x\").projectDir = file(\"x/$y\")\n";
        let named = "include 'a:c', 'b'\nproject(':a').name = 'z'\n";
        for (settings, dir, want) in [
            ("include 'a'", "a", ":a"),
            // Included in a way that is not read.
            ("include 'a'", "c", "="),
            (moved, "x", ":a"),
            (moved, "b", ":b"),
            (moved, "a", "?"),
            (moved, "a/c", "?"),
            (moved, "x/c", "="),
            (moved, "c", "="),
            (starts, "b", ":b"),
            (starts, "x/q", "?"),
            (starts, "a-1", "?"),
            (starts, "c", "="),
            (named, "a", ":z"),
            (named, "a/c", ":a:c"),
            (named, "a/d", "?"),
            (named, "z", "?"),
            // Two in one folder.
            (
                "include 'a', 'b'\nproject(':b').projectDir = file('a')",
                "a",
                "?",
            ),
            (
                "include 'a', 'b'\nif (x) project(':b').projectDir = file('a')",
                "a",
                "?",
            ),
            (
                "include 'a', 'b'\nif (x) project(':b').projectDir = file('a')",
                "b",
                "?",
            ),
            // One that is named in plain text stays known.
            ("include 'a', 'b'\nproject(':b').projectDir = x", "a", ":a"),
            ("include 'a', 'b'\nproject(':b').projectDir = x", "c", "?"),
            ("include 'a'\nproject(\":$x\").name = 'z'", "c", "?"),
            // It can be `:a` that is meant.
            (
                "include 'a'\nproject(':a').name = x\nproject(':b').name = 'c'",
                "d",
                "?",
            ),
            (
                "include 'a', 'b'\nproject(':a').name = x\nproject(':b').name = 'c'",
                "d",
                "=",
            ),
        ] {
            assert_eq!(of(settings, dir), want, "{settings} {dir}");
        }
        let of = projects(moved, false);
        assert!(of.can_be(":a", "x") && !of.can_be(":a", "a") && of.can_be(":c", "c"));
        assert!(of.is_a_path(":a") && of.is_a_path(":c") && of.is_placed(":a"));
        let of = projects("include 'a'\nproject(':a').name = x", false);
        assert!(!of.is_a_path(":a"));
        let of = projects("include 'a', 'b'\nproject(':a').projectDir = x", false);
        assert!(!of.is_placed(":a") && of.is_placed(":b"));
    }

    /// Settings with more projects than are kept, or cut off anywhere, are read
    /// to an end.
    #[test]
    fn settings_of_any_length_are_read() {
        let many: String = (0..MAX_INCLUDED + 10)
            .map(|i| format!("include 'a{i}'\n"))
            .collect();
        let of = projects(&many, false);
        assert_eq!(of.of("a1", ":a1"), Found::Unknown);
        let of = projects(&"include 'a'\n".repeat(MAX_INCLUDED + 10), false);
        assert_eq!(of.of("a", ":a"), Found::One(&of.all[0]));
        // What is written out has an end too, and so has what is applied.
        let row = |n: usize| {
            let names: Vec<String> = (0..n).map(|i| format!("'a{i}'")).collect();
            format!("[{}]", names.join(", "))
        };
        let loops = format!(
            "{0}.each {{ x -> {0}.each {{ include \"$x-$it\" }} }}",
            row(600)
        );
        assert_eq!(projects(&loops, false).of("a", ":a"), Found::Unknown);
        let applied = |settings: &str, script: &str| {
            let get = |_: &str| Some(Rc::new(layout(&lex(script, false, 8), false)));
            let of = read(&lex(settings, false, 8), false, &BTreeSet::new(), &get);
            of.of("a", ":a") == Found::Unknown
        };
        let twice = |n: usize| "apply from: 'x'\n".repeat(n);
        assert!(!applied(&twice(3), "include 'a'"));
        assert!(applied(&twice(MAX_READ + 1), "include 'a'"));
        let long = "include 'a'\n".repeat(MAX_STEPS / 100);
        assert!(!applied(&twice(50), &long) && applied(&twice(110), &long));
        // Brackets and closures in one another.
        let deep = format!("{}'a'{}", "(".repeat(5000), ")".repeat(5000));
        let _ = all(&deep, false);
        let deep = format!(
            "['a'].each {{ m -> {}include m{} }}",
            "x { y -> ".repeat(100),
            "}".repeat(100)
        );
        assert_eq!(all(&deep, false), "");
        let wide = "project(\":q$x\").name = 'z'\n".repeat(MAX_WIDE + 1);
        let of = projects(&format!("include 'a'\n{wide}"), false);
        assert_eq!(of.of("a", ":a"), Found::Unknown);
        let text = "include 'a:b'\nproject(\":a\").with { name = 'x' }\nif (x) project(':b').projectDir = new File(rootDir, \"$y/z\")\n";
        for end in 0..=text.len() {
            for kotlin in [false, true] {
                let _ = all(text.get(..end).unwrap_or_default(), kotlin);
            }
        }
    }
}
