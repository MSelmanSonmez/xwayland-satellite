//! Recognizing an X cursor image as an image of a configured cursor theme.
//!
//! X clients hand the server pixels, not names, so the images of the theme's cursor files are
//! hashed once and incoming images are looked up in that table. A recognized image can then be
//! named to the compositor (`wp_cursor_shape_v1`), which draws it at the size of the output.
//! Every size and animation frame in a file is listed. Themes are only ever added: clients
//! keep the images of the theme they loaded after the setting changes.

use log::{debug, info};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hasher};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;

/// Largest cursor image side looked at, in pixels.
pub(crate) const MAX_SIDE: i32 = 256;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 64 * 1024;
const MAX_CHUNKS: u32 = 4096;
const MAX_THEMES_IN_CHAIN: usize = 16;

/// libXcursor's default search path.
const DEFAULT_PATH: &str = "~/.local/share/icons:~/.icons:/usr/share/icons:/usr/share/pixmaps:\
~/.cursors:/usr/share/cursors/xorg-x11:/usr/X11R6/lib/X11/icons";

/// Cursor file names of each shape: CSS names, then the X font and legacy hash names. The
/// order decides which shape an image shared by several names gets.
const NAMES: &[(Shape, &[&str])] = &[
    (
        Shape::Default,
        &["default", "left_ptr", "arrow", "top_left_arrow"],
    ),
    (
        Shape::Pointer,
        &[
            "pointer",
            "hand2",
            "hand1",
            "hand",
            "pointing_hand",
            "9d800788f1b08800ae810202380a0822",
            "e29285e634086352946a0e7090d73106",
        ],
    ),
    (Shape::Text, &["text", "xterm", "ibeam"]),
    (Shape::Wait, &["wait", "watch"]),
    (
        Shape::Progress,
        &[
            "progress",
            "left_ptr_watch",
            "half-busy",
            "00000000000000020006000e7e9ffc3f",
            "08e8e1c95fe2fc01f976f1e063a24ccd",
            "3ecb610c1bf2410f44200f48c40d3599",
        ],
    ),
    (
        Shape::Help,
        &[
            "help",
            "question_arrow",
            "whats_this",
            "left_ptr_help",
            "d9ce0ab605698f320427677b458ad60b",
            "5c6cd98b3f3ebcb1f9c7f1c204630408",
        ],
    ),
    (Shape::ContextMenu, &["context-menu"]),
    (Shape::Cell, &["cell", "plus"]),
    (Shape::Crosshair, &["crosshair", "cross", "tcross"]),
    (Shape::VerticalText, &["vertical-text"]),
    (
        Shape::Grab,
        &["grab", "openhand", "5aca4d189052212118709018842178c0"],
    ),
    (
        Shape::Grabbing,
        &["grabbing", "closedhand", "208530c400c041818281048008011002"],
    ),
    (
        Shape::NotAllowed,
        &[
            "not-allowed",
            "forbidden",
            "crossed_circle",
            "circle",
            "03b6e0fcb3499374a867c041f52298f0",
        ],
    ),
    (Shape::NoDrop, &["no-drop", "dnd-no-drop"]),
    (
        Shape::Alias,
        &[
            "alias",
            "link",
            "dnd-link",
            "3085a0e285430894940527032f8b26df",
            "640fb0e74195791501fd1ed57b41487f",
            "a2a266d0498c3104214a47bd64ab0fc8",
        ],
    ),
    (
        Shape::Copy,
        &[
            "copy",
            "dnd-copy",
            "1081e37283d90000800003c07f3ef6bf",
            "6407b0e94181790501fd1e167b474872",
            "b66166c04f8c3109214a4fbd64a50fc8",
        ],
    ),
    (
        Shape::Move,
        &[
            "move",
            "dnd-move",
            "4498f0e0c1937ffe01fd06f973665830",
            "9081237383d90e509aa00f00170e968f",
        ],
    ),
    (Shape::AllScroll, &["all-scroll", "fleur", "size_all"]),
    (
        Shape::EwResize,
        &[
            "ew-resize",
            "sb_h_double_arrow",
            "h_double_arrow",
            "size_hor",
            "size-hor",
            "028006030e0e7ebffc7f7070c0600140",
        ],
    ),
    (
        Shape::NsResize,
        &[
            "ns-resize",
            "sb_v_double_arrow",
            "v_double_arrow",
            "size_ver",
            "size-ver",
            "double_arrow",
            "00008160000006810000408080010102",
        ],
    ),
    (
        Shape::NeswResize,
        &[
            "nesw-resize",
            "size_bdiag",
            "size-bdiag",
            "fd_double_arrow",
            "fcf1c3c7cd4491d801f1e1c78f100000",
        ],
    ),
    (
        Shape::NwseResize,
        &[
            "nwse-resize",
            "size_fdiag",
            "size-fdiag",
            "bd_double_arrow",
            "c7088f0f3e6c8088236ef8e1e3e70000",
        ],
    ),
    (
        Shape::ColResize,
        &["col-resize", "split_h", "14fef782d02440884392942c11205230"],
    ),
    (
        Shape::RowResize,
        &["row-resize", "split_v", "2870a09082c103050810ffdffffe0204"],
    ),
    (Shape::EResize, &["e-resize", "right_side"]),
    (Shape::NResize, &["n-resize", "top_side"]),
    (Shape::NeResize, &["ne-resize", "top_right_corner"]),
    (Shape::NwResize, &["nw-resize", "top_left_corner"]),
    (Shape::SResize, &["s-resize", "bottom_side"]),
    (Shape::SeResize, &["se-resize", "bottom_right_corner"]),
    (Shape::SwResize, &["sw-resize", "bottom_left_corner"]),
    (Shape::WResize, &["w-resize", "left_side"]),
    (
        Shape::ZoomIn,
        &["zoom-in", "f41c0e382c94c0958e07017e42b00462"],
    ),
    (
        Shape::ZoomOut,
        &["zoom-out", "f41c0e382c97c0938e07017e42800402"],
    ),
];

/// What identifies a cursor image: its size and a hash of its ARGB8888 pixels.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ImageKey {
    width: i32,
    height: i32,
    hash: u64,
}

impl ImageKey {
    /// `pixels` are the rows without padding. `None` for a fully transparent image, which
    /// hides the cursor and must never be turned into a visible shape.
    pub fn new(width: i32, height: i32, pixels: &[u8]) -> Option<Self> {
        if pixels.chunks_exact(4).all(|pixel| pixel[3] == 0) {
            return None;
        }
        let mut hasher = DefaultHasher::new();
        hasher.write(pixels);
        Some(Self {
            width,
            height,
            hash: hasher.finish(),
        })
    }
}

/// The images of every theme loaded so far. Clones share the table.
#[derive(Clone, Default)]
pub(crate) struct CursorThemes(Arc<Mutex<Table>>);

#[derive(Default)]
struct Table {
    search_path: Vec<PathBuf>,
    shapes: HashMap<ImageKey, Shape>,
    requested: HashSet<String>,
    loading: Vec<JoinHandle<()>>,
}

impl CursorThemes {
    pub fn new(search_path: Vec<PathBuf>) -> Self {
        let themes = Self::default();
        themes.table().search_path = search_path;
        themes
    }

    /// `XCURSOR_PATH`, or libXcursor's default.
    pub fn from_environment() -> Self {
        let path = std::env::var("XCURSOR_PATH").unwrap_or_else(|_| DEFAULT_PATH.to_owned());
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let path = path
            .split(':')
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| match entry.strip_prefix("~/") {
                Some(rest) => home.as_ref().map(|home| home.join(rest)),
                None => Some(PathBuf::from(entry)),
            })
            .collect();
        Self::new(path)
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads `theme` (and what it inherits) on a thread of its own, once per name.
    pub fn load(&self, theme: &str) {
        let mut table = self.table();
        if !is_theme_name(theme) || !table.requested.insert(theme.to_owned()) {
            return;
        }
        let themes = self.clone();
        let theme = theme.to_owned();
        let search_path = table.search_path.clone();
        let thread = std::thread::Builder::new()
            .name("cursor-theme".into())
            .spawn(move || {
                let start = Instant::now();
                let shapes = read_theme(&search_path, &theme);
                info!(
                    "cursor theme {theme}: {} images read in {:?}",
                    shapes.len(),
                    start.elapsed()
                );
                let mut table = themes.table();
                for (key, shape) in shapes {
                    table.shapes.entry(key).or_insert(shape);
                }
            });
        match thread {
            Ok(thread) => table.loading.push(thread),
            Err(error) => debug!("could not start reading the cursor theme: {error}"),
        }
    }

    /// Blocks until every theme asked for has been read.
    #[cfg(test)]
    pub fn wait(&self) {
        let loading = std::mem::take(&mut self.table().loading);
        for thread in loading {
            thread.join().unwrap();
        }
    }

    /// Whether no image is known (yet).
    pub fn is_empty(&self) -> bool {
        self.table().shapes.is_empty()
    }

    pub fn lookup(&self, key: &ImageKey) -> Option<Shape> {
        self.table().shapes.get(key).copied()
    }
}

fn is_theme_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// The contents of a regular file of at most `limit` bytes. Anything else (missing, a FIFO,
/// a symlink loop, too large) is `None`.
fn read_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut data)
        .ok()?;
    Some(data)
}

/// `theme` and the themes it inherits, in the order libXcursor searches them.
fn theme_chain(search_path: &[PathBuf], theme: &str) -> Vec<String> {
    let mut chain: Vec<String> = Vec::new();
    let mut pending = vec![theme.to_owned()];
    while let Some(theme) = pending.pop() {
        if chain.len() >= MAX_THEMES_IN_CHAIN || chain.contains(&theme) {
            continue;
        }
        let inherits = search_path
            .iter()
            .find_map(|dir| read_file(&dir.join(&theme).join("index.theme"), MAX_INDEX_BYTES))
            .map(|index| inherited_themes(&String::from_utf8_lossy(&index)))
            .unwrap_or_default();
        chain.push(theme);
        pending.extend(inherits.into_iter().rev());
    }
    chain
}

fn inherited_themes(index: &str) -> Vec<String> {
    index
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Inherits")?
                .trim_start()
                .strip_prefix('=')
        })
        .map(|value| {
            value
                .split([',', ';', ':', ' ', '\t'])
                .filter(|name| is_theme_name(name))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn read_theme(search_path: &[PathBuf], theme: &str) -> HashMap<ImageKey, Shape> {
    let chain = theme_chain(search_path, theme);
    let mut shapes = HashMap::new();
    // Aliases are symlinks: each file is read once.
    let mut read = HashSet::new();
    for (shape, names) in NAMES {
        for name in *names {
            let file = chain
                .iter()
                .flat_map(|theme| {
                    search_path
                        .iter()
                        .map(move |dir| dir.join(theme).join("cursors").join(name))
                })
                .find_map(|path| {
                    let metadata = std::fs::metadata(&path).ok()?;
                    metadata
                        .is_file()
                        .then(|| (path, (metadata.dev(), metadata.ino())))
                });
            let Some((path, identity)) = file else {
                continue;
            };
            if !read.insert(identity) {
                continue;
            }
            let Some(data) = read_file(&path, MAX_FILE_BYTES) else {
                continue;
            };
            for key in cursor_images(&data) {
                shapes.entry(key).or_insert(*shape);
            }
        }
    }
    shapes
}

/// The visible images of an Xcursor file; whatever is malformed is skipped.
fn cursor_images(data: &[u8]) -> Vec<ImageKey> {
    const IMAGE: u32 = 0xfffd_0002;
    const IMAGE_HEADER: usize = 36;
    let word = |at: usize| {
        let bytes = data.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let image = |toc: usize| {
        if word(toc)? != IMAGE {
            return None;
        }
        let chunk = word(toc + 8)? as usize;
        let side = |at: usize| {
            let side = i32::try_from(word(chunk.checked_add(at)?)?).ok()?;
            (1..=MAX_SIDE).contains(&side).then_some(side)
        };
        let (width, height) = (side(16)?, side(20)?);
        let start = chunk.checked_add(IMAGE_HEADER)?;
        let length = (width * height * 4) as usize;
        ImageKey::new(width, height, data.get(start..start.checked_add(length)?)?)
    };

    if data.get(..4) != Some(b"Xcur") {
        return Vec::new();
    }
    let (Some(header), Some(count)) = (word(4), word(12)) else {
        return Vec::new();
    };
    (0..count.min(MAX_CHUNKS) as usize)
        .filter_map(|index| image((header as usize).checked_add(index * 12)?))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An Xcursor file with one image per `(side, argb)`.
    pub(crate) fn xcursor_file(images: &[(u32, u32)]) -> Vec<u8> {
        let mut data = b"Xcur".to_vec();
        let push = |data: &mut Vec<u8>, word: u32| data.extend_from_slice(&word.to_le_bytes());
        for word in [16, 0x1_0000, images.len() as u32] {
            push(&mut data, word);
        }
        let mut position = 16 + 12 * images.len() as u32;
        for &(side, _) in images {
            for word in [0xfffd_0002, side, position] {
                push(&mut data, word);
            }
            position += 36 + side * side * 4;
        }
        for &(side, argb) in images {
            for word in [36, 0xfffd_0002, side, 1, side, side, 1, 1, 0] {
                push(&mut data, word);
            }
            for _ in 0..side * side {
                push(&mut data, argb);
            }
        }
        data
    }

    /// A directory of cursor themes, removed when dropped.
    pub(crate) struct ThemeDir(pub PathBuf);

    impl ThemeDir {
        pub fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("satellite-cursor-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub fn cursor(&self, theme: &str, name: &str, images: &[(u32, u32)]) {
            let cursors = self.0.join(theme).join("cursors");
            std::fs::create_dir_all(&cursors).unwrap();
            std::fs::write(cursors.join(name), xcursor_file(images)).unwrap();
        }

        pub fn inherits(&self, theme: &str, parents: &str) {
            let dir = self.0.join(theme);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("index.theme"),
                format!("[Icon Theme]\nInherits={parents}\n"),
            )
            .unwrap();
        }
    }

    impl Drop for ThemeDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn key(side: i32, argb: u32) -> ImageKey {
        ImageKey::new(
            side,
            side,
            &argb.to_le_bytes().repeat((side * side) as usize),
        )
        .unwrap()
    }

    fn load(dir: &ThemeDir, themes: &[&str]) -> CursorThemes {
        let loaded = CursorThemes::new(vec![dir.0.clone()]);
        for theme in themes {
            loaded.load(theme);
        }
        loaded.wait();
        loaded
    }

    #[test]
    fn every_image_of_a_file_maps_to_the_shape_of_its_name() {
        let dir = ThemeDir::new("names");
        dir.cursor("t", "left_ptr", &[(4, 0xff00_0001), (8, 0xff00_0001)]);
        dir.cursor("t", "xterm", &[(4, 0xff00_0002), (4, 0xff00_0003)]);
        dir.cursor("t", "hand2", &[(4, 0xff00_0004)]);
        dir.cursor("t", "sb_h_double_arrow", &[(4, 0xff00_0005)]);
        dir.cursor("t", "not-a-shape", &[(4, 0xff00_0006)]);
        let themes = load(&dir, &["t"]);

        for (side, argb, shape) in [
            (4, 0xff00_0001, Some(Shape::Default)),
            (8, 0xff00_0001, Some(Shape::Default)),
            (4, 0xff00_0002, Some(Shape::Text)),
            (4, 0xff00_0003, Some(Shape::Text)),
            (4, 0xff00_0004, Some(Shape::Pointer)),
            (4, 0xff00_0005, Some(Shape::EwResize)),
            (4, 0xff00_0006, None),
            (8, 0xff00_0002, None),
        ] {
            assert_eq!(themes.lookup(&key(side, argb)), shape, "{side} {argb:#x}");
        }
    }

    #[test]
    fn transparent_images_are_never_listed() {
        assert_eq!(ImageKey::new(2, 2, &[0; 16]), None);
        let dir = ThemeDir::new("transparent");
        dir.cursor("t", "default", &[(4, 0)]);
        assert!(load(&dir, &["t"]).is_empty());
    }

    #[test]
    fn inherited_themes_fill_only_the_missing_names() {
        let dir = ThemeDir::new("inherits");
        dir.inherits("child", "parent, missing");
        // A loop must end.
        dir.inherits("parent", "child");
        dir.cursor("child", "default", &[(4, 0xff00_0001)]);
        dir.cursor("parent", "default", &[(4, 0xff00_0002)]);
        dir.cursor("parent", "text", &[(4, 0xff00_0003)]);
        let themes = load(&dir, &["child"]);

        assert_eq!(themes.lookup(&key(4, 0xff00_0001)), Some(Shape::Default));
        assert_eq!(themes.lookup(&key(4, 0xff00_0002)), None);
        assert_eq!(themes.lookup(&key(4, 0xff00_0003)), Some(Shape::Text));
    }

    #[test]
    fn a_later_theme_is_added_to_the_earlier_one() {
        let dir = ThemeDir::new("later");
        dir.cursor("one", "default", &[(4, 0xff00_0001)]);
        dir.cursor("two", "text", &[(4, 0xff00_0002)]);
        let themes = load(&dir, &["one"]);
        assert_eq!(themes.lookup(&key(4, 0xff00_0002)), None);

        themes.load("two");
        themes.wait();
        assert_eq!(themes.lookup(&key(4, 0xff00_0001)), Some(Shape::Default));
        assert_eq!(themes.lookup(&key(4, 0xff00_0002)), Some(Shape::Text));
    }

    #[test]
    fn broken_theme_files_are_skipped() {
        let dir = ThemeDir::new("broken");
        let cursors = dir.0.join("t").join("cursors");
        std::fs::create_dir_all(&cursors).unwrap();
        let good = xcursor_file(&[(4, 0xff00_0001)]);
        let mut huge_side = good.clone();
        huge_side[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut huge_count = good.clone();
        huge_count[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut far_chunk = good.clone();
        far_chunk[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(cursors.join("default"), &good[..good.len() - 1]).unwrap();
        std::fs::write(cursors.join("text"), huge_side).unwrap();
        std::fs::write(cursors.join("pointer"), far_chunk).unwrap();
        std::fs::write(cursors.join("wait"), b"Xcur").unwrap();
        std::fs::write(cursors.join("help"), b"not a cursor").unwrap();
        // A sparse file over the size limit, a symlink loop and a directory.
        std::fs::File::create(cursors.join("cell"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        std::os::unix::fs::symlink("crosshair", cursors.join("crosshair")).unwrap();
        std::fs::create_dir(cursors.join("copy")).unwrap();
        assert!(load(&dir, &["t"]).is_empty());

        // The chunk count is only an upper bound; the images present are still read.
        std::fs::write(cursors.join("alias"), huge_count).unwrap();
        let themes = load(&dir, &["t"]);
        assert_eq!(themes.lookup(&key(4, 0xff00_0001)), Some(Shape::Alias));
    }

    #[test]
    fn missing_and_unsafe_theme_names_are_ignored() {
        let dir = ThemeDir::new("missing");
        let themes = load(&dir, &["nowhere", "", "..", "a/b"]);
        assert!(themes.is_empty());
    }
}
