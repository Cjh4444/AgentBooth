//! Files and images in a prompt. The prompt's own text says what is attached, as
//! `@path` and `[image 1]`, so queued, returned and set-aside prompts keep theirs.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    io::{BufRead, BufReader, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use agent_client_protocol::v1::schema::{ContentBlock, ImageContent, ResourceLink};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    agent::FromAgent,
    text::one_line,
    thumb::{Thumb, smaller},
};

/// 5 MB once encoded, the most Claude takes.
const IMAGE_LIMIT: usize = 3_750_000;
/// The largest that is read. Anything over `IMAGE_LIMIT` is shrunk to fit.
const SOURCE_LIMIT: usize = 40_000_000;
/// Encoded bytes in one prompt.
const PROMPT_LIMIT: usize = 20_000_000;
const IMAGES: usize = 20;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Files the picker looks through, and folder entries it reads to find them.
const FILES: usize = 20_000;
const SHOWN: usize = 50;
/// Mentions checked in one prompt, so pasted text can't stall the window.
const MENTIONS: usize = 200;

/// The results of work done off the UI thread.
pub enum Found {
    Files(Vec<String>),
    /// The branch the agent's folder is on, or nothing.
    Branch(String),
    /// A PNG in base64, and a preview if there can be one.
    Image(Result<(String, Option<Arc<Thumb>>), String>),
    /// The same for a pasted path, with what was pasted in case it can't be used.
    ImageFile(String, Result<(String, Option<Arc<Thumb>>), String>),
}

#[derive(Default)]
pub struct Attach {
    /// Where results go. Without it, nothing is looked up.
    pub events: Option<UnboundedSender<FromAgent>>,
    /// Whether the agent takes images, once it has said.
    pub images_ok: Option<bool>,
    images: VecDeque<(usize, String, Option<Arc<Thumb>>)>,
    last_image: usize,
    pasting: Option<Instant>,
    /// Project files as (lowercase, as written).
    files: Vec<(String, String)>,
    listing: bool,
    open: bool,
}

impl Attach {
    pub fn work(&self, job: impl FnOnce() -> Found + Send + 'static) -> bool {
        let Some(events) = self.events.clone() else { return false };
        std::thread::spawn(move || _ = events.send(FromAgent::Found(job())));
        true
    }

    /// Take over the images of a prompt that moves here.
    pub fn carry(&mut self, old: Self) {
        (self.images, self.last_image) = (old.images, old.last_image);
    }

    /// Look the files up again each time the picker opens.
    pub fn picker(&mut self, open: bool, folder: &Path) {
        if open && !self.open && !self.listing {
            let folder = folder.to_owned();
            self.listing = self.work(move || Found::Files(list(&folder)));
        }
        self.open = open;
    }

    pub fn listed(&mut self, files: Vec<String>) {
        self.listing = false;
        self.files = files.into_iter().map(|f| (f.to_lowercase(), f)).collect();
    }

    /// Files matching what was typed after the `@`, best first, ready to insert.
    pub fn find(&self, typed: &str) -> Vec<(String, String)> {
        let query = typed.to_lowercase();
        let mut found = Vec::new();
        for (lower, path) in &self.files {
            if path == typed {
                return Vec::new();
            }
            let name = lower.rsplit('/').next().unwrap_or(lower);
            let mut rest = lower.chars();
            let rank = if name.starts_with(&query) {
                0
            } else if name.contains(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else if query.chars().all(|q| rest.any(|c| c == q)) {
                3
            } else {
                continue;
            };
            found.push((rank, path.len(), path));
        }
        if found.len() > SHOWN {
            found.select_nth_unstable(SHOWN);
            found.truncate(SHOWN);
        }
        found.sort_unstable();
        let quote = |p: &String| if p.contains(' ') { format!("@\"{p}\"") } else { format!("@{p}") };
        found.into_iter().map(|(.., p)| (quote(p), String::new())).collect()
    }

    /// Start reading an image from the clipboard.
    pub fn paste(&mut self) -> Result<(), &'static str> {
        match self.images_ok {
            None => return Err("Images can be added once the agent has started"),
            Some(false) => return Err("This agent doesn't take images"),
            Some(true) => {}
        }
        if !self.busy() && self.work(|| Found::Image(clipboard_image())) {
            self.pasting = Some(Instant::now());
        }
        Ok(())
    }

    /// Terminals such as iTerm save a pasted image and paste its path. Start reading
    /// it if that's what this is. False if it's ordinary text.
    pub fn paste_file(&mut self, pasted: &str) -> bool {
        let Some(path) = image_path(pasted).filter(|_| self.images_ok == Some(true) && !self.busy()) else {
            return false;
        };
        let pasted = pasted.to_owned();
        let started = self.work(move || Found::ImageFile(pasted, image_file(&path)));
        if started {
            self.pasting = Some(Instant::now());
        }
        started
    }

    /// Whether an image is on its way. A stuck clipboard stops counting after a while.
    fn busy(&self) -> bool {
        self.pasting.is_some_and(|t| t.elapsed() < Duration::from_secs(5))
    }

    pub fn failed(&mut self) {
        self.pasting = None;
    }

    /// Keep an image and return its marker. `in_use` is every unsent prompt.
    pub fn pasted(
        &mut self,
        image: Result<(String, Option<Arc<Thumb>>), String>,
        in_use: &str,
    ) -> Result<String, String> {
        self.pasting = None;
        let (image, thumb) = image?;
        if self.images.len() >= IMAGES {
            let old = self.images.iter().position(|(n, ..)| !image_numbers(in_use).any(|u| u == *n));
            self.images.remove(old.ok_or("Too many images are waiting to be sent")?);
        }
        self.last_image += 1;
        self.images.push_back((self.last_image, image, thumb));
        Ok(format!("[image {}]", self.last_image))
    }

    fn images(&self, text: &str) -> impl Iterator<Item = &String> {
        self.images.iter().filter(|(n, ..)| image_numbers(text).any(|u| u == *n)).map(|(_, data, _)| data)
    }

    /// Previews of the images in a prompt.
    pub fn previews(&self, text: &str) -> Vec<Arc<Thumb>> {
        let used = self.images.iter().filter(|(n, ..)| image_numbers(text).any(|u| u == *n));
        used.filter_map(|(.., thumb)| thumb.clone()).collect()
    }

    /// Why a prompt can't go yet, if it can't.
    pub fn check(&self, text: &str) -> Result<(), String> {
        if self.busy() {
            return Err("Still reading the image. Try again in a moment".into());
        }
        let gone = |n: &usize| (1..=self.last_image).contains(n) && !self.images.iter().any(|(i, ..)| i == n);
        if let Some(n) = image_numbers(text).find(gone) {
            return Err(format!("[image {n}] is no longer here. Remove it and paste it again"));
        }
        if self.images(text).map(String::len).sum::<usize>() > PROMPT_LIMIT {
            return Err("That's too much image data for one prompt".into());
        }
        if self.images_ok != Some(true) && self.images(text).next().is_some() {
            return Err("This agent doesn't take images".into());
        }
        Ok(())
    }

    /// The prompt as typed, then a link for each file and the images.
    pub fn blocks(&self, folder: &Path, text: &str) -> Vec<ContentBlock> {
        let mut blocks = vec![ContentBlock::from(text)];
        if let Ok(root) = folder.canonicalize() {
            let mut seen = Vec::new();
            for name in mentions(text).take(MENTIONS) {
                // "@a.rs," is a file and a comma, unless a file has that name.
                let bare = name.trim_end_matches(|c: char| ".,;:!?)]}'\"".contains(c));
                let found = [name, bare].into_iter().find_map(|n| Some((n, inside(&root, n)?)));
                if let Some((name, path)) = found.filter(|(_, p)| !seen.contains(p)) {
                    blocks.push(ContentBlock::ResourceLink(ResourceLink::new(name, file_uri(&path))));
                    seen.push(path);
                }
            }
        }
        if self.images_ok == Some(true) {
            let image = |data: &String| ContentBlock::Image(ImageContent::new(data.clone(), "image/png"));
            blocks.extend(self.images(text).map(image));
        }
        blocks
    }
}

/// The lines that can attach something. Comments on a plan quote the agent, which
/// mustn't choose files or images.
fn own_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|l| !l.starts_with('>'))
}

fn image_numbers(text: &str) -> impl Iterator<Item = usize> {
    own_lines(text).flat_map(|l| l.split("[image ").skip(1)).filter_map(|s| s.split_once(']')?.0.parse().ok())
}

/// What follows each `@` that starts a word.
fn mentions(text: &str) -> impl Iterator<Item = &str> {
    own_lines(text).flat_map(|line| {
        line.match_indices('@').filter_map(|(i, _)| {
            let rest = &line[i + 1..];
            if line[..i].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
                return None;
            }
            match rest.strip_prefix('"') {
                Some(quoted) => quoted.split_once('"').map(|(name, _)| name),
                None => rest.split_whitespace().next().filter(|_| !rest.starts_with(char::is_whitespace)),
            }
        })
    })
}

/// The real path of a file, only if it is inside `root`, which must be canonical.
fn inside(root: &Path, name: &str) -> Option<PathBuf> {
    let path = root.join(name).canonicalize().ok()?;
    (path.starts_with(root) && path.is_file()).then_some(path)
}

fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            uri.push(b.into());
        } else {
            _ = write!(uri, "%{b:02X}");
        }
    }
    uri
}

/// The project's files, relative to `folder`.
fn list(folder: &Path) -> Vec<String> {
    let Ok(root) = folder.canonicalize() else { return Vec::new() };
    let mut files = git_files(&root).unwrap_or_else(|| walk(&root));
    // A name that can't be shown exactly as it is could pass for another file.
    files.retain(|f| !f.contains('"') && one_line(f) == *f && inside(&root, f).is_some());
    files
}

/// What git tracks or would track. `None` outside a repository.
fn git_files(root: &Path) -> Option<Vec<String>> {
    let mut child = Command::new("git")
        // A repository's own settings may name a program for git to run here.
        .args(["-c", "core.fsmonitor=false", "ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let names = BufReader::new(child.stdout.take()?).split(0).take(FILES);
    let files: Vec<String> = names.map_while(Result::ok).filter_map(|n| String::from_utf8(n).ok()).collect();
    if files.len() == FILES {
        _ = child.kill();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    (ok || !files.is_empty()).then_some(files)
}

/// Files in a folder without git, nearest first. Links to folders aren't followed.
fn walk(root: &Path) -> Vec<String> {
    let (mut files, mut folders, mut read) = (Vec::new(), VecDeque::from([root.to_owned()]), 0);
    while let Some(folder) = folders.pop_front() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            read += 1;
            if read > FILES {
                return files;
            }
            let name = entry.file_name();
            if name.as_bytes().starts_with(b".") || name == "node_modules" || name == "target" {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push_back(entry.path());
            } else if let Some(path) = entry.path().strip_prefix(root).ok().and_then(Path::to_str) {
                files.push(path.to_owned());
            }
        }
    }
    files
}

fn clipboard_image() -> Result<(String, Option<Arc<Thumb>>), String> {
    let run = || {
        let mut child = Command::new("osascript")
            .args(["-e", "the clipboard as «class PNGf»"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut out = Vec::new();
        // Two digits a byte, and room to notice one that is too large.
        let limit = SOURCE_LIMIT as u64 * 2 + 100;
        if let Some(stdout) = child.stdout.take() {
            stdout.take(limit).read_to_end(&mut out)?;
        }
        if out.len() as u64 == limit {
            _ = child.kill();
        }
        child.wait()?;
        Ok(out)
    };
    let out = run().map_err(|e: std::io::Error| format!("Couldn't read the clipboard: {e}"))?;
    loaded(png(&out)?)
}

fn loaded(mut png: Vec<u8>) -> Result<(String, Option<Arc<Thumb>>), String> {
    if png.len() > IMAGE_LIMIT {
        png = smaller(&png, IMAGE_LIMIT).ok_or_else(too_large)?;
    }
    Ok((base64(&png), Thumb::new(&png).map(Arc::new)))
}

/// The path in a paste that is nothing but the full path of a PNG, quoted or escaped as for a shell.
fn image_path(pasted: &str) -> Option<PathBuf> {
    let text = pasted.trim();
    let quoted = ['\'', '"'].iter().find_map(|q| text.strip_prefix(*q)?.strip_suffix(*q));
    let path = quoted.map_or_else(|| text.replace('\\', ""), str::to_owned);
    let image = path.starts_with('/') && path.to_lowercase().ends_with(".png") && !path.contains(['\n', '\r']);
    image.then(|| path.into())
}

fn image_file(path: &Path) -> Result<(String, Option<Arc<Thumb>>), String> {
    let read = || {
        // Opening something else, such as a pipe, could wait forever.
        if !path.metadata()?.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.take(SOURCE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().map_err(|e: std::io::Error| format!("Couldn't read that image: {e}"))?;
    if bytes.len() > SOURCE_LIMIT {
        return Err(too_large());
    }
    if bytes.starts_with(PNG) { loaded(bytes) } else { Err("That file isn't a PNG image".into()) }
}

fn too_large() -> String {
    format!("That image is over {} MB, or too large to shrink", SOURCE_LIMIT / 1_000_000)
}

/// The image in what osascript prints: `«data PNGf` and hex digits.
fn png(out: &[u8]) -> Result<Vec<u8>, String> {
    let none = "There's no image on the clipboard";
    let start = out.windows(4).position(|w| w == b"PNGf").ok_or(none)? + 4;
    // Two digits a byte, and what osascript puts after them.
    if out.len() - start > SOURCE_LIMIT * 2 + 8 {
        return Err(too_large());
    }
    let digits: Vec<u8> = out[start..].iter().map_while(|b| Some((*b as char).to_digit(16)? as u8)).collect();
    let bytes: Vec<u8> = digits.as_chunks::<2>().0.iter().map(|[a, b]| a << 4 | b).collect();
    if bytes.starts_with(PNG) { Ok(bytes) } else { Err(none.into()) }
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = u32::from_be_bytes([0, c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)]);
        for i in 0..4 {
            let digit = DIGITS[(n >> (18 - 6 * i)) as usize & 63];
            out.push(if i <= c.len() { digit.into() } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    fn links(folder: &Path, text: &str) -> Vec<String> {
        let blocks = Attach::default().blocks(folder, text);
        assert!(matches!(&blocks[0], ContentBlock::Text(t) if t.text == text));
        let link = |b: &ContentBlock| match b {
            ContentBlock::ResourceLink(l) => l.uri.rsplit('/').next().unwrap().to_owned(),
            _ => panic!("not a link"),
        };
        blocks[1..].iter().map(link).collect()
    }

    #[test]
    fn only_real_files_inside_the_project_become_links() {
        let room = tempfile::tempdir().unwrap();
        let project = room.path().join("project");
        fs::create_dir_all(project.join("src")).unwrap();
        for f in ["src/a.rs", "my notes#1.md", "../secret"] {
            fs::write(project.join(f), "x").unwrap();
        }
        symlink("../secret", project.join("link")).unwrap();
        symlink("..", project.join("up")).unwrap();
        symlink("src/a.rs", project.join("alias")).unwrap();
        assert_eq!(links(&project, "see @src/a.rs, @\"my notes#1.md\" and @alias"), ["a.rs", "my%20notes%231.md"]);
        let secret = room.path().join("secret").display().to_string();
        let bad = format!("@../secret @link @up/secret @{secret} @src @missing @ src/a.rs me@src/a.rs @\"src/a.rs");
        assert_eq!(links(&project, &bad), [""; 0]);
        assert_eq!(links(&project, "> the agent wrote\n> @src/a.rs\n\nno"), [""; 0]);
        let listed = list(&project);
        assert!(listed.contains(&"src/a.rs".into()) && !listed.iter().any(|f| f.contains("secret") || f == "link"));
    }

    #[test]
    fn the_picker_skips_ignored_files_and_names_that_hide_something() {
        let room = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(Command::new("git").args(args).current_dir(room.path()).status().unwrap().success())
        };
        git(&["init", "-q"]);
        // A repository must not get to run its own program.
        git(&["config", "core.fsmonitor", "touch ran; false"]);
        for f in ["app.rs", "build.log", "evil\u{1b}[2J.rs", "a\nb.rs", "txt.\u{202e}exe"] {
            fs::write(room.path().join(f), "x").unwrap();
        }
        fs::write(room.path().join(".gitignore"), "*.log").unwrap();
        let mut files = list(room.path());
        files.sort();
        assert_eq!(files, [".gitignore", "app.rs"]);
        assert!(!room.path().join("ran").exists());
    }

    #[test]
    fn the_best_match_comes_first() {
        let mut a = Attach::default();
        a.listed(["src/main/x.rs", "docs/domain.md", "src/Main.rs", "my file.rs"].map(String::from).to_vec());
        let names = |q| a.find(q).into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(names("main"), ["@src/Main.rs", "@docs/domain.md", "@src/main/x.rs"]);
        assert_eq!(names("smrs"), ["@src/Main.rs", "@src/main/x.rs"]);
        assert_eq!(names("my"), ["@\"my file.rs\""]);
        assert_eq!(names("src/Main.rs"), [""; 0], "nothing left to complete");
    }

    #[test]
    fn clipboard_images_are_checked_and_limited() {
        let hex = |b: &[u8]| b.iter().fold(String::from("«data PNGf"), |s, b| s + &format!("{b:02X}")) + "»\n";
        let real = b"\x89PNG\r\n\x1a\nrest";
        assert_eq!(png(hex(real).as_bytes()).unwrap(), real);
        for bad in [hex(b"<svg>"), String::new(), "PNGf".into()] {
            assert!(png(bad.as_bytes()).unwrap_err().contains("no image"));
        }
        let huge = format!("«data PNGf{}", "0".repeat(SOURCE_LIMIT * 2 + 9));
        assert!(png(huge.as_bytes()).unwrap_err().contains("over"));
        assert_eq!(
            ["", "a", "ab", "abc", "\u{ff}~?"].map(|s| base64(s.as_bytes())),
            ["", "YQ==", "YWI=", "YWJj", "w79+Pw=="]
        );
    }

    #[test]
    fn only_a_paste_that_is_just_the_path_of_an_image_is_read() {
        for (pasted, path) in
            [("/a/b.png ", "/a/b.png"), ("/a/b\\ c.PNG", "/a/b c.PNG"), ("'/a/b c.png'", "/a/b c.png")]
        {
            assert_eq!(image_path(pasted), Some(path.into()));
        }
        for text in ["", "b.png", "see /a/b.png", "/a/b.txt", "/a\n/b.png", "/a.png\n/b.png", "~/b.png", "'"] {
            assert_eq!(image_path(text), None, "{text}");
        }
        let room = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            fs::write(room.path().join(name), bytes).unwrap();
            image_file(&room.path().join(name))
        };
        assert!(file("good.png", &crate::thumb::tests::sample(8, 8)).unwrap().1.is_some());
        assert!(file("secret.png", b"password").is_err());
        assert!(file("big.png", &[PNG, &vec![0; IMAGE_LIMIT]].concat()).unwrap_err().contains("over"));
        assert!(image_file(room.path()).is_err() && image_file(Path::new("/no/such.png")).is_err());
        assert!(Command::new("mkfifo").arg(room.path().join("pipe.png")).status().unwrap().success());
        assert!(image_file(&room.path().join("pipe.png")).is_err());
    }

    #[test]
    fn old_images_make_room_but_never_ones_still_waiting() {
        let mut a = Attach { images_ok: Some(true), ..Attach::default() };
        for _ in 0..IMAGES {
            a.pasted(Ok(("x".into(), None)), "").unwrap();
        }
        assert_eq!(a.pasted(Ok(("x".into(), None)), "keep [image 1]").unwrap(), "[image 21]");
        assert!(a.check("[image 1] [image 99]").is_ok());
        assert!(a.check("[image 2]").unwrap_err().contains("paste it again"));
        let all: String = (1..=21).map(|n| format!("[image {n}]")).collect();
        assert!(a.pasted(Ok(("x".into(), None)), &all).is_err());
        a.images_ok = Some(false);
        assert!(a.check("[image 1]").is_err() && a.blocks(Path::new("/"), "[image 1]").len() == 1);
    }
}
