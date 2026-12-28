use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// Names the repository at `root`, the same for every clone and worktree of one `origin`. It is
/// a hash, so that a token in the address is never stored or shown.
pub fn repo_key(root: &Path) -> String {
    let identity = match common_dir(root) {
        Some(common) => match origin_url(&common) {
            Some(url) => address(&url, &common),
            None => canonical(&common),
        },
        None => canonical(root),
    };
    blake3::hash(&identity).to_hex()[..32].to_owned()
}

/// The git folder that all worktrees of the checkout at `root` share.
fn common_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let git = if dot_git.is_dir() {
        dot_git
    } else {
        let link = fs::read(dot_git).ok()?;
        root.join(line_path(link.strip_prefix(b"gitdir: ")?))
    };
    Some(match fs::read(git.join("commondir")) {
        Ok(common) => git.join(line_path(&common)),
        Err(_) => git,
    })
}

fn line_path(mut line: &[u8]) -> &Path {
    while let [rest @ .., b'\n' | b'\r'] = line {
        line = rest;
    }
    Path::new(OsStr::from_bytes(line))
}

fn canonical(path: &Path) -> Vec<u8> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path.into_os_string().as_bytes().to_vec()
}

fn origin_url(common: &Path) -> Option<String> {
    let config = fs::read(common.join("config")).ok()?;
    let mut in_origin = false;
    for line in String::from_utf8_lossy(&config).lines() {
        let mut line = line.trim_start();
        if let Some(header) = line.strip_prefix('[') {
            let Some((section, rest)) = header.split_once(']') else {
                continue;
            };
            in_origin = is_origin(section);
            line = rest;
        }
        if in_origin
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            return Some(config_value(value)).filter(|url| !url.is_empty());
        }
    }
    None
}

/// Git ignores the case of a section name and keeps the case of a quoted remote name.
fn is_origin(section: &str) -> bool {
    match section.split_once(' ') {
        Some((kind, name)) => kind.eq_ignore_ascii_case("remote") && name.trim() == "\"origin\"",
        None => section.eq_ignore_ascii_case("remote.origin"),
    }
}

fn config_value(raw: &str) -> String {
    let mut value = String::new();
    let mut quoted = false;
    let mut chars = raw.trim().chars();
    while let Some(next) = chars.next() {
        match next {
            '"' => quoted = !quoted,
            '\\' => value.extend(chars.next()),
            '#' | ';' if !quoted => break,
            _ => value.push(next),
        }
    }
    value.trim_end().to_owned()
}

/// `url` without its user name, password, `.git` suffix and the letter case of its host.
fn address(url: &str, common: &Path) -> Vec<u8> {
    let host = |authority: &str| {
        authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host)
            .to_lowercase()
    };
    if let Some((scheme, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let address = format!("{scheme}://{}{}", host(authority), without_suffix(path));
        return address.into_bytes();
    }
    match url.split_once(':') {
        // As in git, a slash before the first colon makes it a local path.
        Some((authority, path)) if !authority.contains('/') => {
            format!("{}:{}", host(authority), without_suffix(path)).into_bytes()
        }
        _ => {
            // Relative to the checkout, so that unrelated `../upstream` origins stay apart.
            let checkout = common.parent().unwrap_or(common);
            let path = canonical(&checkout.join(url));
            let path = path.strip_suffix(b"/").unwrap_or(&path);
            path.strip_suffix(b".git").unwrap_or(path).to_vec()
        }
    }
}

fn without_suffix(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/')
}
