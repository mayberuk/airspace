use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use airspace_decl::repo_key;
use tempfile::{TempDir, tempdir};

fn hashed(identity: &[u8]) -> String {
    blake3::hash(identity).to_hex()[..32].to_owned()
}

fn clone_with(temp: &TempDir, name: &str, config: &str) -> PathBuf {
    let root = temp.path().join(name);
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".git/config"), config).unwrap();
    root
}

fn origin(url: &str) -> String {
    format!(
        "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
    )
}

fn worktree(temp: &TempDir, main: &Path, name: &str) -> PathBuf {
    let git = main.join(".git/worktrees").join(name);
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("commondir"), "../..\n").unwrap();
    let root = temp.path().join(name);
    fs::create_dir(&root).unwrap();
    fs::write(root.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
    root
}

fn path_hash(path: &Path) -> String {
    hashed(path.canonicalize().unwrap().as_os_str().as_bytes())
}

#[test]
fn two_clones_and_a_worktree_of_one_origin_share_a_key() {
    let temp = tempdir().unwrap();
    let config = origin("https://example.com/org/repo.git");
    let first = clone_with(&temp, "first", &config);
    let second = clone_with(&temp, "second", &config);
    let tree = worktree(&temp, &first, "tree");
    let expected = hashed(b"https://example.com/org/repo");
    for root in [first, second, tree] {
        assert_eq!(repo_key(&root), expected, "{}", root.display());
    }
}

#[test]
fn user_name_password_host_case_and_git_suffix_do_not_change_the_key() {
    let temp = tempdir().unwrap();
    let rows: [(&str, &[&str]); 4] = [
        (
            "https://example.com/Org/Repo",
            &[
                "https://example.com/Org/Repo.git",
                "https://Example.COM/Org/Repo",
                "https://someone@example.com/Org/Repo.git",
                "https://someone:ghp_secret@example.com/Org/Repo.git",
                "https://oauth2:p@ss@EXAMPLE.com/Org/Repo.git/",
            ],
        ),
        (
            "ssh://example.com:2222/Org/Repo",
            &[
                "ssh://git@example.com:2222/Org/Repo.git",
                "ssh://git:secret@Example.com:2222/Org/Repo",
            ],
        ),
        (
            "example.com:Org/Repo",
            &[
                "git@example.com:Org/Repo.git",
                "token123@EXAMPLE.com:Org/Repo",
            ],
        ),
        ("/srv/Git/Repo", &["/srv/Git/Repo.git"]),
    ];
    for (index, (identity, urls)) in rows.into_iter().enumerate() {
        for (variant, url) in urls.iter().chain([&identity]).enumerate() {
            let root = clone_with(&temp, &format!("{index}-{variant}"), &origin(url));
            assert_eq!(repo_key(&root), hashed(identity.as_bytes()), "{url}");
        }
    }
}

#[test]
fn the_origin_is_read_as_git_writes_it() {
    let temp = tempdir().unwrap();
    let url = "https://example.com/a/b";
    let rows = [
        "[remote \"upstream\"]\n\turl = https://example.com/no\n[remote \"origin\"]\n\turl = https://example.com/a/b\n",
        "[Remote \"origin\"]\n\tURL=\"https://example.com/a/b\" # mirror\n",
        "[remote \"origin\"] url = https://example.com/a/b ; mirror\n",
        "[remote.origin]\n\turl = https://example.com/a/b\n\turl = https://example.com/second\n",
    ];
    for (index, config) in rows.into_iter().enumerate() {
        let root = clone_with(&temp, &index.to_string(), config);
        assert_eq!(repo_key(&root), hashed(url.as_bytes()), "{config}");
    }
}

#[test]
fn a_relative_origin_is_resolved_from_the_checkout() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("source.git");
    fs::create_dir(&source).unwrap();
    let root = clone_with(&temp, "clone", &origin("../source.git"));
    let expected = source.canonicalize().unwrap().with_extension("");
    assert_eq!(repo_key(&root), hashed(expected.as_os_str().as_bytes()));
}

#[test]
fn without_an_origin_the_key_names_the_shared_git_folder() {
    let temp = tempdir().unwrap();
    let main = clone_with(
        &temp,
        "main",
        "[remote \"Origin\"]\n\turl = https://example.com/a\n[remote \"fork\"]\n\turl = https://example.com/b\n",
    );
    let tree = worktree(&temp, &main, "tree");
    let expected = path_hash(&main.join(".git"));
    assert_eq!(repo_key(&main), expected);
    assert_eq!(repo_key(&tree), expected);
}

#[test]
fn a_relative_git_link_without_a_common_folder_is_its_own_git_folder() {
    let temp = tempdir().unwrap();
    let git = temp.path().join("modules/sub");
    fs::create_dir_all(&git).unwrap();
    let root = temp.path().join("sub");
    fs::create_dir(&root).unwrap();
    fs::write(root.join(".git"), "gitdir: ../modules/sub\n").unwrap();
    assert_eq!(repo_key(&root), path_hash(&git));
    fs::write(git.join("config"), origin("https://example.com/sub")).unwrap();
    assert_eq!(repo_key(&root), hashed(b"https://example.com/sub"));
}

#[test]
fn without_git_the_key_names_the_canonical_path() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("plain");
    fs::create_dir(&root).unwrap();
    let link = temp.path().join("link");
    symlink(&root, &link).unwrap();
    assert_eq!(repo_key(&root), path_hash(&root));
    assert_eq!(repo_key(&link), path_hash(&root));
    fs::write(root.join(".git"), "not a git link\n").unwrap();
    assert_eq!(repo_key(&root), path_hash(&root));
}
