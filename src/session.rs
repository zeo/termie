//! session persistence: the on-disk shape of the saved windows: each one's
//! bounds and tab/split tree plus each pane's last cwd and shell kind.
//! serialized with the in-house json (no serde). the app builds a SessionFile
//! from its live tree on a short debounce and rebuilds the tree from it on a
//! bare launch. each process owns one shared session.json, last-writer-wins.
//! version 1 files held a single window at the top level and still load

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::plugin::json::Json;

const VERSION: u32 = 2;
const MAX_RESTORED_WINDOWS: usize = 16;
const MAX_RESTORED_TABS: usize = 64;
const MAX_RESTORED_PANES: usize = 128;
const MAX_RESTORED_SHELL_BYTES: usize = 128;
const MAX_RESTORED_CWD_BYTES: usize = 32 * 1024;
const MAX_RESTORED_TITLE_BYTES: usize = 1024;

/// every saved window, the main one first
pub struct SessionFile {
    pub windows: Vec<WindowSnap>,
}

pub struct WindowSnap {
    pub active_tab: usize,
    pub tabs: Vec<TabSnap>,
    /// the window's last outer position + inner size, restored on next launch;
    /// None in older files or when the window was minimized at save time
    pub bounds: Option<WindowBounds>,
}

/// saved outer position + inner size of the window (physical pixels), plus
/// whether it was maximized
#[derive(Clone)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Clone)]
pub struct TabSnap {
    /// in-order index of the focused leaf within this tab's tree, so focus can
    /// be re-keyed after restore renumbers pane ids
    pub focused_leaf: usize,
    pub root: NodeSnap,
    /// user-given tab name overriding the cwd label (None = use the cwd)
    pub title: Option<String>,
    /// user-picked tab tint, an ansi palette index 1-6
    pub color: Option<u8>,
    /// saved-history file per leaf, in leaf order; "" where a pane saved none
    pub buffers: Vec<String>,
}

/// numeric buffer file; old layout files used pane IDs for the number
fn buffer_name_ok(name: &str) -> bool {
    name.len() <= 24 && name.strip_suffix(".vt").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A clean save owns fresh buffer files until its session.json is published.
/// Names keep the on-disk numeric .vt format so older saved sessions still load.
pub struct StagedBuffers<'a> {
    dir: &'a Path,
    created: Vec<String>,
    committed: bool,
}

impl<'a> StagedBuffers<'a> {
    pub fn new(dir: &'a Path) -> io::Result<Self> {
        crate::ensure_user_dir(dir)?;
        Ok(Self { dir, created: Vec::new(), committed: false })
    }

    pub fn write(&mut self, text: &[u8]) -> io::Result<String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        for _ in 0..64 {
            let name = format!("{}.vt", now.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)));
            let result = fs::OpenOptions::new().write(true).create_new(true).open(self.dir.join(&name));
            match result {
                Ok(mut file) => {
                    self.created.push(name.clone());
                    file.write_all(text)?;
                    file.sync_all()?;
                    return Ok(name);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not allocate a new session buffer"))
    }
}

impl Drop for StagedBuffers<'_> {
    fn drop(&mut self) {
        if !self.committed {
            for name in &self.created {
                let _ = fs::remove_file(self.dir.join(name));
            }
        }
    }
}

/// Publish the new snapshot before removing any files referenced by the last
/// one. Do not sweep the buffer directory: another save may have staged files
/// there which are not yet visible in session.json.
pub fn commit_snapshot<'a>(
    buffers: Option<&Path>,
    save_history: bool,
    previous: impl IntoIterator<Item = &'a str>,
    snapshot: impl FnOnce(Option<&mut StagedBuffers<'_>>) -> io::Result<Option<String>>,
    publish: impl FnOnce(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut staged = buffers.filter(|_| save_history).map(StagedBuffers::new).transpose()?;
    let Some(text) = snapshot(staged.as_mut())? else {
        return Ok(());
    };
    publish(text.as_bytes())?;
    if let Some(staged) = &mut staged {
        staged.committed = true;
    }
    if let Some(dir) = buffers {
        for name in previous.into_iter().filter(|name| buffer_name_ok(name)) {
            if !staged.as_ref().is_some_and(|staged| staged.created.iter().any(|new| new == name)) {
                let _ = fs::remove_file(dir.join(name));
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
pub enum NodeSnap {
    Leaf {
        cwd: Option<String>,
        shell: String,
        /// a command line run instead of the shell; only cli layouts set it and
        /// it is never saved
        command: Option<Vec<String>>,
    },
    Split {
        vertical: bool,
        ratio: f32,
        a: Box<NodeSnap>,
        b: Box<NodeSnap>,
    },
}

impl SessionFile {
    pub fn buffer_names(&self) -> impl Iterator<Item = &str> {
        self.windows.iter().flat_map(|window| &window.tabs)
            .flat_map(|tab| &tab.buffers)
            .map(String::as_str)
    }

    pub fn to_json_string(&self) -> String {
        Json::obj([
            ("version", Json::Num(VERSION as f64)),
            ("windows", Json::Arr(self.windows.iter().map(WindowSnap::to_json).collect())),
        ])
        .to_string()
    }

    /// parse a saved session; None on absent/corrupt/empty so the caller falls
    /// back to a single fresh shell. the tab and pane caps span every window
    pub fn parse(text: &str) -> Option<SessionFile> {
        let v = Json::parse(text)?;
        let mut left = (MAX_RESTORED_TABS, MAX_RESTORED_PANES);
        let windows: Vec<WindowSnap> = match v.get("windows").and_then(Json::as_array) {
            Some(list) => list
                .iter()
                .take(MAX_RESTORED_WINDOWS)
                .filter_map(|w| WindowSnap::from_json(w, &mut left))
                .collect(),
            None => WindowSnap::from_json(&v, &mut left).into_iter().collect(),
        };
        (!windows.is_empty()).then_some(SessionFile { windows })
    }
}

impl WindowSnap {
    fn to_json(&self) -> Json {
        let mut pairs = vec![
            ("active_tab".to_string(), Json::Num(self.active_tab as f64)),
            ("tabs".to_string(), Json::Arr(self.tabs.iter().map(TabSnap::to_json).collect())),
        ];
        if let Some(w) = &self.bounds {
            pairs.push(("window".to_string(), w.to_json()));
        }
        Json::Obj(pairs.into_iter().collect())
    }

    fn from_json(v: &Json, (tabs_left, panes_left): &mut (usize, usize)) -> Option<WindowSnap> {
        let tabs: Vec<TabSnap> = v
            .get("tabs")
            .and_then(Json::as_array)?
            .iter()
            .take(*tabs_left)
            .filter_map(|tab| TabSnap::from_json(tab, panes_left))
            .collect();
        if tabs.is_empty() {
            return None;
        }
        *tabs_left -= tabs.len();
        let active_tab = v.get("active_tab").and_then(Json::as_f64).unwrap_or(0.0) as usize;
        let bounds = v.get("window").and_then(WindowBounds::from_json);
        Some(WindowSnap { active_tab, tabs, bounds })
    }
}

impl WindowBounds {
    fn to_json(&self) -> Json {
        Json::obj([
            ("x", Json::Num(self.x as f64)),
            ("y", Json::Num(self.y as f64)),
            ("w", Json::Num(self.width as f64)),
            ("h", Json::Num(self.height as f64)),
            ("max", Json::Bool(self.maximized)),
        ])
    }

    fn from_json(v: &Json) -> Option<WindowBounds> {
        Some(WindowBounds {
            x: v.get("x").and_then(Json::as_f64)? as i32,
            y: v.get("y").and_then(Json::as_f64)? as i32,
            width: v.get("w").and_then(Json::as_f64)? as u32,
            height: v.get("h").and_then(Json::as_f64)? as u32,
            // absent in older files: default to not-maximized
            maximized: v.get("max").and_then(Json::as_bool).unwrap_or(false),
        })
    }
}

impl TabSnap {
    fn to_json(&self) -> Json {
        let mut pairs = vec![
            ("focused_leaf".to_string(), Json::Num(self.focused_leaf as f64)),
            ("root".to_string(), self.root.to_json()),
        ];
        if let Some(t) = &self.title {
            pairs.push(("title".to_string(), Json::Str(t.clone())));
        }
        if let Some(c) = self.color {
            pairs.push(("color".to_string(), Json::Num(c as f64)));
        }
        if self.buffers.iter().any(|b| !b.is_empty()) {
            let names = self.buffers.iter().map(|b| Json::Str(b.clone())).collect();
            pairs.push(("buffers".to_string(), Json::Arr(names)));
        }
        Json::Obj(pairs.into_iter().collect())
    }

    fn from_json(v: &Json, panes_left: &mut usize) -> Option<TabSnap> {
        let focused_leaf = v.get("focused_leaf").and_then(Json::as_f64).unwrap_or(0.0) as usize;
        let mut remaining = *panes_left;
        let root = NodeSnap::from_json(v.get("root")?, &mut remaining)?;
        *panes_left = remaining;
        let title = v
            .get("title")
            .and_then(Json::as_str)
            .filter(|title| title.len() <= MAX_RESTORED_TITLE_BYTES)
            .map(str::to_string);
        let color = v
            .get("color")
            .and_then(Json::as_f64)
            .map(|n| n as u8)
            .filter(|c| (1..=6).contains(c));
        let buffers = v
            .get("buffers")
            .and_then(Json::as_array)
            .map(|list| {
                list.iter()
                    .take(MAX_RESTORED_PANES)
                    .map(|b| b.as_str().filter(|n| buffer_name_ok(n)).unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        Some(TabSnap { focused_leaf, root, title, color, buffers })
    }
}

impl NodeSnap {
    /// Visit every original leaf in order, even after a failure. A split
    /// collapses to its surviving side, but healthy splits keep their geometry.
    pub fn rebuild<T>(
        &self,
        spawn: &mut impl FnMut(Option<&str>, &str, Option<&[String]>) -> Option<T>,
        split: &impl Fn(bool, f32, T, T) -> T,
    ) -> Option<T> {
        match self {
            Self::Leaf { cwd, shell, command } => spawn(cwd.as_deref(), shell, command.as_deref()),
            Self::Split { vertical, ratio, a, b } => {
                let left = a.rebuild(spawn, split);
                let right = b.rebuild(spawn, split);
                match (left, right) {
                    (Some(left), Some(right)) => Some(split(*vertical, *ratio, left, right)),
                    (left, right) => left.or(right),
                }
            }
        }
    }

    fn to_json(&self) -> Json {
        match self {
            NodeSnap::Leaf { cwd, shell, .. } => {
                // cwd is optional: omit the key when unknown rather than null
                let mut pairs = vec![
                    ("kind".to_string(), Json::Str("leaf".to_string())),
                    ("shell".to_string(), Json::Str(shell.clone())),
                ];
                if let Some(c) = cwd {
                    pairs.push(("cwd".to_string(), Json::Str(c.clone())));
                }
                Json::Obj(pairs.into_iter().collect())
            }
            NodeSnap::Split { vertical, ratio, a, b } => Json::obj([
                ("kind", Json::Str("split".to_string())),
                ("dir", Json::Str(if *vertical { "v" } else { "h" }.to_string())),
                ("ratio", Json::Num(*ratio as f64)),
                ("a", a.to_json()),
                ("b", b.to_json()),
            ]),
        }
    }

    fn from_json(v: &Json, panes_left: &mut usize) -> Option<NodeSnap> {
        match v.get_str("kind")? {
            "leaf" => {
                *panes_left = panes_left.checked_sub(1)?;
                Some(NodeSnap::Leaf {
                    cwd: v
                        .get("cwd")
                        .and_then(Json::as_str)
                        .filter(|cwd| cwd.len() <= MAX_RESTORED_CWD_BYTES)
                        .map(str::to_string),
                    shell: v
                        .get_str("shell")
                        .filter(|shell| shell.len() <= MAX_RESTORED_SHELL_BYTES)
                        .unwrap_or("auto")
                        .to_string(),
                    command: None,
                })
            }
            "split" => Some(NodeSnap::Split {
                vertical: v.get_str("dir").unwrap_or("v") == "v",
                ratio: (v.get("ratio").and_then(Json::as_f64).unwrap_or(0.5) as f32).clamp(0.05, 0.95),
                a: Box::new(NodeSnap::from_json(v.get("a")?, panes_left)?),
                b: Box::new(NodeSnap::from_json(v.get("b")?, panes_left)?),
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_leaf(shell: &str) -> NodeSnap {
        NodeSnap::Leaf { cwd: None, shell: shell.into(), command: None }
    }

    fn mock_split(a: NodeSnap, b: NodeSnap, vertical: bool, ratio: f32) -> NodeSnap {
        NodeSnap::Split { vertical, ratio, a: Box::new(a), b: Box::new(b) }
    }

    #[test]
    fn rebuild_visits_both_sides_and_collapses_only_failed_branches() {
        let saved = mock_split(mock_leaf("first"), mock_leaf("second"), true, 0.4);
        for (failing, expected) in [("first", Some("second")), ("second", Some("first")), ("both", None)] {
            let mut attempted = Vec::new();
            let rebuilt = saved.rebuild(
                &mut |_, shell, _| {
                    attempted.push(shell.to_string());
                    (failing != "both" && shell != failing).then(|| shell.to_string())
                },
                &|_, _, _, _| panic!("only one or zero leaves should survive"),
            );
            assert_eq!(attempted, ["first", "second"]);
            assert_eq!(rebuilt.as_deref(), expected);
        }
    }

    #[test]
    fn rebuild_preserves_orientation_and_ratio_of_healthy_nested_split() {
        let saved = mock_split(
            mock_leaf("missing"),
            mock_split(mock_leaf("left"), mock_leaf("right"), false, 0.25),
            true,
            0.6,
        );
        let rebuilt = saved.rebuild(
            &mut |_, shell, _| (shell != "missing").then(|| shell.to_string()),
            &|vertical, ratio, a, b| format!("{vertical}:{ratio}({a},{b})"),
        );
        assert_eq!(rebuilt.as_deref(), Some("false:0.25(left,right)"));
    }

    #[test]
    fn roundtrips_a_split_tree() {
        let win = WindowSnap {
            active_tab: 1,
            tabs: vec![
                TabSnap {
                    focused_leaf: 0,
                    root: NodeSnap::Leaf { cwd: Some("C:/a".into()), shell: "pwsh".into(), command: None },
                    title: None,
                    color: None,
                    buffers: vec!["7.vt".into()],
                },
                TabSnap {
                    focused_leaf: 1,
                    root: NodeSnap::Split {
                        vertical: true,
                        ratio: 0.4,
                        a: Box::new(NodeSnap::Leaf { cwd: None, shell: "cmd".into(), command: None }),
                        b: Box::new(NodeSnap::Leaf { cwd: Some("C:/b".into()), shell: "wsl".into(), command: None }),
                    },
                    title: Some("build".into()),
                    color: Some(4),
                    buffers: Vec::new(),
                },
            ],
            bounds: Some(WindowBounds { x: -12, y: 40, width: 1200, height: 800, maximized: true }),
        };
        let sf = SessionFile { windows: vec![win] };
        let mut file = SessionFile::parse(&sf.to_json_string()).expect("parse");
        let back = file.windows.remove(0);
        assert_eq!(back.active_tab, 1);
        assert_eq!(back.tabs.len(), 2);
        let w = back.bounds.expect("window bounds round-trip");
        assert_eq!((w.x, w.y, w.width, w.height, w.maximized), (-12, 40, 1200, 800, true));
        match &back.tabs[0].root {
            NodeSnap::Leaf { cwd, shell, .. } => {
                assert_eq!(cwd.as_deref(), Some("C:/a"));
                assert_eq!(shell, "pwsh");
            }
            _ => panic!("expected leaf"),
        }
        assert_eq!(back.tabs[1].focused_leaf, 1);
        assert_eq!(back.tabs[0].title, None);
        assert_eq!(back.tabs[1].title.as_deref(), Some("build"));
        assert_eq!(back.tabs[0].color, None);
        assert_eq!(back.tabs[1].color, Some(4));
        assert_eq!((back.tabs[0].buffers.as_slice(), back.tabs[1].buffers.len()), (["7.vt".to_string()].as_slice(), 0));
        match &back.tabs[1].root {
            NodeSnap::Split { vertical, ratio, a, b } => {
                assert!(*vertical);
                assert!((*ratio - 0.4).abs() < 1e-6);
                assert!(matches!(**a, NodeSnap::Leaf { cwd: None, .. }));
                assert!(matches!(&**b, NodeSnap::Leaf { cwd: Some(_), .. }));
            }
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn version_one_files_load_as_one_window() {
        let first = |text: &str| SessionFile::parse(text).expect("parse").windows.remove(0);
        // a file with tabs but no window key loads with no bounds
        let no_win = r#"{"tabs":[{"root":{"kind":"leaf","shell":"pwsh"}}]}"#;
        assert!(first(no_win).bounds.is_none());
        // a window without the "max" key defaults to not-maximized
        let no_max = r#"{"version":1,"active_tab":0,"tabs":[{"root":{"kind":"leaf","shell":"pwsh"}}],"window":{"x":10,"y":20,"w":800,"h":600}}"#;
        let w = first(no_max).bounds.expect("window");
        assert_eq!((w.x, w.y, w.width, w.height, w.maximized), (10, 20, 800, 600, false));
    }

    #[test]
    fn keeps_every_window_and_shares_the_caps() {
        let leaf = |shell: &str| TabSnap {
            focused_leaf: 0,
            root: NodeSnap::Leaf { cwd: None, shell: shell.into(), command: None },
            title: None,
            color: None,
            buffers: Vec::new(),
        };
        let sf = SessionFile {
            windows: vec![
                WindowSnap { active_tab: 0, tabs: vec![leaf("pwsh")], bounds: None },
                WindowSnap {
                    active_tab: 1,
                    tabs: vec![leaf("cmd"), leaf("wsl")],
                    bounds: Some(WindowBounds { x: 5, y: 6, width: 700, height: 500, maximized: false }),
                },
            ],
        };
        let back = SessionFile::parse(&sf.to_json_string()).expect("parse");
        assert_eq!(back.windows.len(), 2);
        assert_eq!((back.windows[1].active_tab, back.windows[1].tabs.len()), (1, 2));
        assert!(back.windows[0].bounds.is_none() && back.windows[1].bounds.is_some());

        let tab = r#"{"root":{"kind":"leaf"}}"#;
        let tabs = std::iter::repeat_n(tab, 40).collect::<Vec<_>>().join(",");
        let win = format!(r#"{{"tabs":[{tabs}]}}"#);
        let wins = std::iter::repeat_n(win.as_str(), MAX_RESTORED_WINDOWS + 4).collect::<Vec<_>>().join(",");
        let back = SessionFile::parse(&format!(r#"{{"windows":[{wins}]}}"#)).expect("parse");
        assert_eq!(back.windows.iter().map(|w| w.tabs.len()).sum::<usize>(), MAX_RESTORED_TABS);
        assert_eq!(back.windows.len(), 2);
        assert!(SessionFile::parse(r#"{"windows":[{"tabs":[]}]}"#).is_none());

        let names = r#"{"tabs":[{"root":{"kind":"leaf"},"buffers":["3.vt","../x.vt","9","",12,"40.vt"]}]}"#;
        let back = SessionFile::parse(names).expect("parse");
        assert_eq!(back.windows[0].tabs[0].buffers, ["3.vt", "", "", "", "", "40.vt"]);
    }

    #[test]
    fn corrupt_or_empty_is_none() {
        assert!(SessionFile::parse("not json").is_none());
        assert!(SessionFile::parse("{}").is_none());
        assert!(SessionFile::parse(r#"{"tabs":[]}"#).is_none());
        // a split missing a child is rejected (whole tab dropped -> empty -> None)
        assert!(SessionFile::parse(r#"{"tabs":[{"root":{"kind":"split","dir":"v","ratio":0.5,"a":{"kind":"leaf","shell":"pwsh"}}}]}"#).is_none());
    }

    #[test]
    fn caps_restored_tabs_and_panes() {
        let leaf = r#"{"root":{"kind":"leaf"}}"#;
        let tabs = std::iter::repeat_n(leaf, MAX_RESTORED_TABS + 1).collect::<Vec<_>>().join(",");
        let session = SessionFile::parse(&format!(r#"{{"tabs":[{tabs}]}}"#)).expect("parse tabs");
        assert_eq!(session.windows[0].tabs.len(), MAX_RESTORED_TABS);

        fn split_tree(depth: usize) -> String {
            if depth == 0 {
                return r#"{"kind":"leaf"}"#.to_string();
            }
            let child = split_tree(depth - 1);
            format!(r#"{{"kind":"split","a":{child},"b":{child}}}"#)
        }

        let root = split_tree(6);
        let tabs = format!(r#"{{"root":{root}}},{{"root":{root}}},{{"root":{root}}}"#);
        let session = SessionFile::parse(&format!(r#"{{"tabs":[{tabs}]}}"#)).expect("parse panes");
        assert_eq!(session.windows[0].tabs.len(), 2);
    }

    #[test]
    fn drops_oversized_optional_session_fields() {
        let title = "t".repeat(MAX_RESTORED_TITLE_BYTES + 1);
        let cwd = "c".repeat(MAX_RESTORED_CWD_BYTES + 1);
        let shell = "s".repeat(MAX_RESTORED_SHELL_BYTES + 1);
        let text = format!(
            r#"{{"tabs":[{{"title":"{title}","root":{{"kind":"leaf","cwd":"{cwd}","shell":"{shell}"}}}}]}}"#
        );
        let session = SessionFile::parse(&text).expect("parse");
        let tab = &session.windows[0].tabs[0];
        assert_eq!(tab.title, None);
        match &tab.root {
            NodeSnap::Leaf { cwd, shell, .. } => {
                assert_eq!(cwd, &None);
                assert_eq!(shell, "auto");
            }
            _ => panic!("expected leaf"),
        }
    }

    struct SaveFixture {
        dir: std::path::PathBuf,
        buffers: std::path::PathBuf,
        layout: std::path::PathBuf,
    }

    impl SaveFixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "termie-session-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&dir).expect("new isolated fixture directory");
            let buffers = dir.join("buffers");
            fs::create_dir(&buffers).unwrap();
            fs::write(buffers.join("1.vt"), "old history").unwrap();
            fs::write(buffers.join("2.vt"), "unrelated history").unwrap();
            let layout = dir.join("session.json");
            fs::write(&layout, Self::layout("1.vt")).unwrap();
            Self { dir, buffers, layout }
        }

        fn layout(name: &str) -> String {
            format!(r#"{{"tabs":[{{"root":{{"kind":"leaf"}},"buffers":["{name}"]}}]}}"#)
        }

        fn publish(&self, bytes: &[u8]) -> io::Result<()> {
            let tmp = self.layout.with_extension("tmp");
            fs::write(&tmp, bytes)?;
            fs::rename(tmp, &self.layout)
        }

        fn assert_previous_intact(&self) {
            assert_eq!(fs::read_to_string(&self.layout).unwrap(), Self::layout("1.vt"));
            assert_eq!(fs::read_to_string(self.buffers.join("1.vt")).unwrap(), "old history");
            assert_eq!(fs::read_to_string(self.buffers.join("2.vt")).unwrap(), "unrelated history");
            assert_eq!(fs::read_dir(&self.buffers).unwrap().count(), 2);
        }
    }

    impl Drop for SaveFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn commits_new_scrollback_before_discarding_the_preceding_buffers() {
        let f = SaveFixture::new();
        let old = SessionFile::parse(&fs::read_to_string(&f.layout).unwrap()).unwrap();
        commit_snapshot(
            Some(&f.buffers),
            true,
            old.buffer_names(),
            |staged| {
                let name = staged.unwrap().write(b"new history")?;
                assert_ne!(name, "1.vt");
                Ok(Some(SaveFixture::layout(&name)))
            },
            |bytes| {
                assert!(f.buffers.join("1.vt").exists());
                f.publish(bytes)
            },
        ).unwrap();
        let saved = SessionFile::parse(&fs::read_to_string(&f.layout).unwrap()).unwrap();
        let name = saved.buffer_names().next().unwrap();
        assert_eq!(fs::read_to_string(f.buffers.join(name)).unwrap(), "new history");
        assert!(!f.buffers.join("1.vt").exists());
        assert_eq!(fs::read_to_string(f.buffers.join("2.vt")).unwrap(), "unrelated history");
    }

    #[test]
    fn failure_to_publish_layout_rolls_back_fresh_buffers() {
        let f = SaveFixture::new();
        let error = commit_snapshot(
            Some(&f.buffers),
            true,
            ["1.vt"],
            |staged| Ok(Some(SaveFixture::layout(&staged.unwrap().write(b"fresh")?))),
            |_| Err(io::Error::other("injected layout rename failure")),
        ).unwrap_err();
        assert_eq!(error.to_string(), "injected layout rename failure");
        f.assert_previous_intact();
    }

    #[test]
    fn failed_history_write_never_publishes_a_partial_snapshot() {
        let f = SaveFixture::new();
        let error = commit_snapshot(
            Some(&f.buffers),
            true,
            ["1.vt"],
            |staged| {
                staged.unwrap().write(b"first pane")?;
                Err(io::Error::new(io::ErrorKind::WriteZero, "injected second pane write failure"))
            },
            |_| panic!("a partial snapshot must not be published"),
        ).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        f.assert_previous_intact();
    }

    #[test]
    fn failure_to_open_staging_directory_does_not_replace_layout() {
        let f = SaveFixture::new();
        let blocked = f.dir.join("blocked");
        fs::write(&blocked, "not a directory").unwrap();
        assert!(commit_snapshot(
            Some(&blocked),
            true,
            ["1.vt"],
            |_| panic!("should not take a snapshot after staging setup fails"),
            |_| panic!("should not publish after staging setup fails"),
        ).is_err());
        f.assert_previous_intact();
    }

    #[test]
    fn empty_snapshot_does_not_replace_previous_layout_or_history() {
        let f = SaveFixture::new();
        commit_snapshot(
            Some(&f.buffers),
            true,
            ["1.vt"],
            |staged| {
                staged.unwrap().write(b"would otherwise be orphaned")?;
                Ok(None)
            },
            |_| panic!("an empty snapshot must not be published"),
        ).unwrap();
        f.assert_previous_intact();
    }

    #[test]
    fn layout_only_writes_prune_history_only_after_success() {
        let f = SaveFixture::new();
        let snapshot = |staged: Option<&mut StagedBuffers<'_>>| {
            assert!(staged.is_none());
            Ok(Some(SaveFixture::layout("")))
        };
        assert!(commit_snapshot(Some(&f.buffers), false, ["1.vt"], snapshot, |_| {
            Err(io::Error::other("injected write failure"))
        }).is_err());
        f.assert_previous_intact();
        commit_snapshot(Some(&f.buffers), false, ["1.vt"], snapshot, |bytes| f.publish(bytes)).unwrap();
        assert_eq!(fs::read_to_string(&f.layout).unwrap(), SaveFixture::layout(""));
        assert!(!f.buffers.join("1.vt").exists());
        assert!(f.buffers.join("2.vt").exists());
    }

}
