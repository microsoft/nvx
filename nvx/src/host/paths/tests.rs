#[cfg(feature = "cli")]
use std::fs;

use super::*;

/// Returns `path` with `/` as the separator of the host.
fn native(path: &str) -> PathBuf {
    PathBuf::from(path.replace('/', std::path::MAIN_SEPARATOR_STR))
}

#[test]
fn paths_are_spelled_with_their_components() {
    for (path, expected) in [
        ("a//b", "a/b"),
        ("a/./b/.", "a/b"),
        ("a/b/", "a/b"),
        ("./a", "./a"),
        ("../a", "../a"),
        ("a/../b", "a/../b"),
        ("/a//b", "/a/b"),
    ] {
        let spelled = normalized(Path::new(path));
        assert_eq!(
            spelled.as_os_str(),
            native(expected).as_os_str(),
            "{path:?}"
        );
    }
    #[cfg(windows)]
    for (path, expected) in [
        ("C:/a//b", r"C:\a\b"),
        (r"\\server\share", r"\\server\share\"),
        (r"\\?\C:\a\work.", r"\\?\C:\a\work."),
        ("D:relative", "D:relative"),
        // `PathBuf::push` would remove these components of a path with a verbatim prefix.
        (r"\\?\C:\base\link\..\share", r"\\?\C:\base\link\..\share"),
        (r"\\?\C:\base\.\share", r"\\?\C:\base\.\share"),
    ] {
        assert_eq!(
            normalized(Path::new(path)).as_os_str(),
            expected,
            "{path:?}"
        );
    }
}

#[test]
fn relative_paths_join_the_directory_without_resolving_anything() {
    let directory = native("/fixture/cwd");
    let directory = absolute(&directory).unwrap();
    for (path, expected) in [
        ("link/share", directory.join("link").join("share")),
        (
            "link/../share",
            directory.join("link").join("..").join("share"),
        ),
    ] {
        assert_eq!(
            absolute_in(&directory, &native(path)).unwrap(),
            expected,
            "{path}"
        );
    }
    let absolute_path = directory.join("elsewhere");
    assert_eq!(
        absolute_in(&native("/other"), &absolute_path).unwrap(),
        absolute_path
    );
    assert_eq!(
        absolute(Path::new("relative")).unwrap(),
        std::env::current_dir().unwrap().join("relative")
    );
}

#[cfg(windows)]
#[test]
fn drive_relative_paths_are_below_the_directory_on_its_drive() {
    let current = std::env::current_dir().unwrap();
    let Some(letter) = drive(&current).map(char::from) else {
        // A current directory on a share has no drive of its own to compare.
        return;
    };
    // A directory on the current directory's drive that is not the current directory, as a
    // share's root is.
    let root = PathBuf::from(format!(r"{letter}:\fixture\share"));
    let lower = letter.to_ascii_lowercase();
    for (path, expected) in [
        (format!("{letter}:secret"), root.join("secret")),
        (
            format!(r"{lower}:secret\deeper"),
            root.join("secret").join("deeper"),
        ),
        (format!("{letter}:"), root.clone()),
    ] {
        assert_eq!(
            absolute_in(&root, Path::new(&path)).unwrap(),
            expected,
            "{path}"
        );
    }
    let verbatim = PathBuf::from(format!(r"\\?\{letter}:\fixture\share"));
    assert_eq!(
        absolute_in(&verbatim, Path::new(&format!("{letter}:secret"))).unwrap(),
        verbatim.join("secret")
    );
    // Another drive's path is below the current directory of that drive.
    let other = if letter == 'Q' { 'R' } else { 'Q' };
    let elsewhere = format!("{other}:secret");
    assert_eq!(
        absolute_in(&root, Path::new(&elsewhere)).unwrap(),
        std::path::absolute(&elsewhere).unwrap()
    );
    // The current directory is below its own drive's.
    assert_eq!(
        absolute(Path::new(&format!("{letter}:relative"))).unwrap(),
        current.join("relative")
    );
}

#[cfg(windows)]
#[test]
fn verbatim_directories_keep_the_components_after_them() {
    let directory = Path::new(r"\\?\C:\base");
    for (path, expected) in [
        (r"link\..\share", r"\\?\C:\base\link\..\share"),
        (r".\share", r"\\?\C:\base\.\share"),
        (r"C:link\..\share", r"\\?\C:\base\link\..\share"),
        (r"\rooted\..\x", r"\\?\C:\rooted\..\x"),
    ] {
        let joined = absolute_in(directory, Path::new(path)).unwrap();
        assert_eq!(joined.as_os_str(), expected, "{path}");
    }
}

#[cfg(feature = "cli")]
#[test]
fn resolution_follows_links_and_keeps_missing_components() {
    let directory = tempfile::tempdir().unwrap();
    let root = resolve(directory.path()).unwrap();
    assert!(root.is_absolute());
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    assert_eq!(resolve(&target).unwrap(), target);
    assert_eq!(
        resolve(&root.join("missing").join("deeper")).unwrap(),
        root.join("missing").join("deeper")
    );
    assert_eq!(
        resolve(&root.join("target").join("..").join("target")).unwrap(),
        target
    );
    let link = root.join("link");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&target, &link);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(&target, &link);
    if linked.is_ok() {
        assert_eq!(resolve(&link).unwrap(), target);
        assert_eq!(resolve(&link.join("child")).unwrap(), target.join("child"));
    }
}

#[cfg(all(feature = "cli", windows))]
#[test]
fn resolution_keeps_the_verbatim_path_that_alone_names_the_object() {
    let directory = tempfile::tempdir().unwrap();
    let verbatim = fs::canonicalize(directory.path()).unwrap();
    assert!(verbatim.to_str().unwrap().starts_with(r"\\?\"));
    let root = resolve(directory.path()).unwrap();
    assert!(!root.to_str().unwrap().starts_with(r"\\?\"), "{root:?}");
    // Windows drops the trailing period of a name in a path without the verbatim prefix.
    let dotted = PathBuf::from(format!(r"{}\work.", verbatim.display()));
    fs::create_dir(&dotted).unwrap();
    assert_eq!(resolve(&dotted).unwrap(), dotted);
}

#[cfg(feature = "cli")]
#[test]
fn resolution_to_create_spells_missing_directories_as_the_host_creates_them() {
    let directory = tempfile::tempdir().unwrap();
    let root = resolve(directory.path()).unwrap();
    // Each path, the path that `resolve` keeps for it, and the directory that Win32 creates
    // through it: Win32 drops the trailing periods and spaces of the last name of a path, and of
    // no other name but for a single period, where other hosts keep them. A `..` cancels a name
    // that Win32 leaves out whole, as it cancels any other, so that only a path that climbs above
    // the missing directories reaches `shared` beside them.
    fs::create_dir(root.join("shared")).unwrap();
    for (spelled, kept, windows) in [
        ("fresh ", "fresh ", "fresh"),
        ("dots..", "dots..", "dots"),
        ("both. ", "both. ", "both"),
        ("mixed .", "mixed .", "mixed"),
        ("single.", "single.", "single"),
        ("nested /child ", "nested /child ", "nested/child"),
        ("missing/...", "missing/...", "missing"),
        ("gone/../state ", "state ", "state"),
        ("lost/.../../shared", "lost/shared", "lost/shared"),
        ("blank/ /../shared", "blank/shared", "blank/shared"),
        ("deep/.../child/../../shared", "deep/shared", "deep/shared"),
        ("out/in/.../../../shared", "out/shared", "out/shared"),
    ] {
        let path = root.join(native(spelled));
        let created = root.join(native(if cfg!(windows) { windows } else { kept }));
        assert_eq!(
            resolve(&path).unwrap(),
            root.join(native(kept)),
            "{spelled:?}"
        );
        assert_eq!(resolve_to_create(&path).unwrap(), created, "{spelled:?}");
        // Once the directory exists, the path names it, as each later command resolves it.
        fs::create_dir_all(&created).unwrap();
        assert_eq!(resolve(&path).unwrap(), created, "{spelled:?}");
        assert_eq!(resolve_to_create(&path).unwrap(), created, "{spelled:?}");
    }
}

#[cfg(all(feature = "cli", windows))]
#[test]
fn resolution_to_create_keeps_the_names_below_a_verbatim_directory() {
    let directory = tempfile::tempdir().unwrap();
    let verbatim = fs::canonicalize(directory.path()).unwrap();
    // Only the verbatim path names a directory whose name ends in a period, and Win32 creates
    // the names below it as they are.
    let dotted = PathBuf::from(format!(r"{}\work.", verbatim.display()));
    fs::create_dir(&dotted).unwrap();
    let child = dotted.join("child ");
    assert_eq!(resolve_to_create(&child).unwrap(), child);
    fs::create_dir(&child).unwrap();
    assert_eq!(resolve_to_create(&child).unwrap(), child);
}

#[cfg(feature = "cli")]
#[test]
fn resolution_cancels_missing_directories_before_parent_components() {
    let directory = tempfile::tempdir().unwrap();
    let root = resolve(directory.path()).unwrap();
    fs::create_dir(root.join("state")).unwrap();
    for (path, expected) in [
        ("missing/../state", "state"),
        ("missing/..", ""),
        ("missing/deeper/../../state", "state"),
        ("missing/../new/child", "new/child"),
    ] {
        assert_eq!(
            resolve(&root.join(native(path))).unwrap(),
            root.join(native(expected)),
            "{path}"
        );
    }
    assert!(!root.join("missing").exists());
}

#[cfg(all(feature = "cli", unix))]
#[test]
fn resolution_keeps_link_semantics_around_missing_parents() {
    let directory = tempfile::tempdir().unwrap();
    let root = resolve(directory.path()).unwrap();
    let target = root.join("elsewhere").join("target");
    fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
    for (path, expected) in [
        ("link/missing/../..", root.join("elsewhere")),
        ("missing/../link/..", root.join("elsewhere")),
        ("link/missing/../../new", root.join("elsewhere/new")),
    ] {
        assert_eq!(resolve(&root.join(path)).unwrap(), expected, "{path}");
    }
    fs::write(root.join("file"), b"").unwrap();
    for path in ["file/../state", "missing/../file/../state"] {
        assert_eq!(
            resolve(&root.join(path)).unwrap_err().kind(),
            io::ErrorKind::NotADirectory,
            "{path}"
        );
    }
    std::os::unix::fs::symlink(target.join("absent"), root.join("dangling")).unwrap();
    for path in [
        "dangling/../state",
        "missing/../dangling/../state",
        "dangling/missing/../../state",
    ] {
        assert_eq!(
            resolve(&root.join(path)).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "{path}"
        );
    }
}
