//! A best-effort hash of the contract's source (ADR 0004): the files Cargo
//! builds it from, found from the manifests without parsing any Rust.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

pub struct Source {
    pub hash: [u8; 8],
    /// Absolute paths, for `include_bytes!` so Cargo rebuilds when one changes.
    pub files: Vec<PathBuf>,
    /// The crate's own features, in `cfg!(feature = ..)` order.
    pub features: Vec<String>,
}

type Toml = toml::Table;

/// The files hashed, keyed by the path the hash records for each, relative to
/// the workspace root, so that both the order and the names are the same in
/// every checkout.
#[derive(Default)]
struct Files {
    root: PathBuf,
    by_name: BTreeMap<String, PathBuf>,
}

impl Files {
    fn insert(&mut self, path: PathBuf) {
        self.by_name.insert(relative(&self.root, &path), path);
    }
}

pub fn hash_crate(manifest_dir: &Path) -> Result<Source, String> {
    let package = normalize(manifest_dir);
    let root = workspace_root(&package)?;
    let mut files = Files { root: root.clone(), ..Files::default() };
    let mut packages = BTreeSet::new();
    let mut queue = vec![package.clone()];
    if let Some(manifest) = read_toml(&root.join("Cargo.toml"))? {
        files.insert(root.join("Cargo.toml"));
        queue.extend(patch_paths(&manifest, &root));
    }
    for dir in package.ancestors() {
        // Cargo reads the extensionless `config` when both exist.
        for name in [".cargo/config", ".cargo/config.toml"] {
            let path = dir.join(name);
            if let Some(config) = read_toml(&path)? {
                files.insert(path);
                queue.extend(patch_paths(&config, dir));
                break;
            }
        }
        if dir == root {
            break;
        }
    }
    // A member's own `Cargo.lock` is ignored by Cargo, which uses the root's.
    let lock = root.join("Cargo.lock");
    if lock.is_file() {
        files.insert(lock);
    }
    let gas_lock = package.join(near_flow_profile::FILE_NAME);
    if gas_lock.is_file() {
        files.insert(gas_lock);
    }
    let mut roots = Roots::default();
    let mut features = Vec::new();
    while let Some(dir) = queue.pop() {
        if !packages.insert(dir.clone()) {
            continue;
        }
        let manifest_path = dir.join("Cargo.toml");
        let Some(manifest) = read_toml(&manifest_path)? else { continue };
        files.insert(manifest_path);
        if dir == package {
            features = own_features(&manifest);
        }
        let build = dir.join("build.rs");
        if build.is_file() {
            files.insert(build);
        }
        rust_sources(&dir.join("src"), &mut files, &mut BTreeSet::new())?;
        let (dep_root, workspace_deps) = roots.of(&dir)?;
        queue.extend(path_dependencies(&manifest, &dir, workspace_deps, &dep_root));
    }

    let mut h = Fnv::new();
    for (name, file) in &files.by_name {
        let bytes = std::fs::read(file).map_err(|e| format!("reading {}: {e}", file.display()))?;
        h.write(name.as_bytes());
        h.write(&[0]);
        h.write(&lf(&bytes));
        h.write(&[0]);
    }
    for f in &features {
        h.write(f.as_bytes());
        h.write(&[0]);
    }
    Ok(Source { hash: h.finish(), files: files.by_name.into_values().collect(), features })
}

/// Each package's workspace root and `[workspace.dependencies]`, which its
/// `workspace = true` dependencies resolve against.
#[derive(Default)]
struct Roots(HashMap<PathBuf, (PathBuf, Toml)>);

impl Roots {
    fn of(&mut self, package: &Path) -> Result<(PathBuf, &Toml), String> {
        let root = workspace_root(package)?;
        if !self.0.contains_key(&root) {
            let deps = read_toml(&root.join("Cargo.toml"))?
                .and_then(|m| m.get("workspace")?.get("dependencies")?.as_table().cloned())
                .unwrap_or_default();
            self.0.insert(root.clone(), (root.clone(), deps));
        }
        let (root, deps) = &self.0[&root];
        Ok((root.clone(), deps))
    }
}

/// The package's workspace root, as Cargo finds it: `package.workspace` when
/// set; else the nearest directory above with a `[workspace]` table, unless
/// that workspace excludes the package, which is then its own root.
fn workspace_root(package: &Path) -> Result<PathBuf, String> {
    let manifest = read_toml(&package.join("Cargo.toml"))?;
    if let Some(dir) = manifest.as_ref().and_then(|m| m.get("package")?.get("workspace")?.as_str()) {
        return Ok(normalize(&package.join(dir)));
    }
    if manifest.as_ref().is_some_and(|m| m.contains_key("workspace")) {
        return Ok(package.to_owned());
    }
    for dir in package.ancestors().skip(1) {
        let Some(root) = read_toml(&dir.join("Cargo.toml"))? else { continue };
        let Some(workspace) = root.get("workspace") else { continue };
        let excluded = workspace
            .get("exclude")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .any(|e| package.starts_with(normalize(&dir.join(e))));
        return Ok(if excluded { package.to_owned() } else { dir.to_owned() });
    }
    Ok(package.to_owned())
}

fn read_toml(path: &Path) -> Result<Option<Toml>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse().map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Every `.rs` file under `dir`, skipping hidden files and directories, and
/// directories already walked (a symlink back up the tree).
fn rust_sources(dir: &Path, out: &mut Files, seen: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
    if !seen.insert(real) {
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("reading {}: {e}", dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            rust_sources(&path, out, seen)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.insert(path);
        }
    }
    Ok(())
}

/// Every dependency that reaches the contract: normal and build, top-level
/// and per target (dev-dependencies don't).
fn contract_dependencies(manifest: &Toml) -> impl Iterator<Item = (&String, &toml::Value)> {
    let mut tables: Vec<&Toml> = Vec::new();
    for key in ["dependencies", "build-dependencies"] {
        tables.extend(manifest.get(key).and_then(toml::Value::as_table));
        for target in
            manifest.get("target").and_then(toml::Value::as_table).into_iter().flat_map(|t| t.values())
        {
            tables.extend(target.get(key).and_then(toml::Value::as_table));
        }
    }
    tables.into_iter().flat_map(|t| t.iter())
}

/// Directories of the path dependencies a manifest names.
fn path_dependencies(manifest: &Toml, dir: &Path, workspace_deps: &Toml, root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for (name, dep) in contract_dependencies(manifest) {
        if let Some(path) = dep.get("path").and_then(toml::Value::as_str) {
            out.push(normalize(&dir.join(path)));
        } else if dep.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
            if let Some(path) =
                workspace_deps.get(name).and_then(|d| d.get("path")).and_then(toml::Value::as_str)
            {
                out.push(normalize(&root.join(path)));
            }
        }
    }
    out
}

/// Directories that `[patch.<registry>]` entries point to.
fn patch_paths(manifest: &Toml, dir: &Path) -> Vec<PathBuf> {
    let registries = manifest.get("patch").and_then(toml::Value::as_table);
    registries
        .into_iter()
        .flat_map(|r| r.values())
        .filter_map(toml::Value::as_table)
        .flat_map(|t| t.values())
        .filter_map(|dep| dep.get("path")?.as_str())
        .map(|path| normalize(&dir.join(path)))
        .collect()
}

/// `[features]`, plus optional dependencies that no feature names as `dep:`.
fn own_features(manifest: &Toml) -> Vec<String> {
    let declared = manifest.get("features").and_then(toml::Value::as_table);
    let mut features: BTreeMap<String, ()> =
        declared.into_iter().flat_map(|t| t.keys()).map(|k| (k.clone(), ())).collect();
    let named_as_dep = |dep: &str| {
        declared
            .into_iter()
            .flat_map(|t| t.values())
            .filter_map(toml::Value::as_array)
            .flatten()
            .any(|v| v.as_str().is_some_and(|s| s == format!("dep:{dep}")))
    };
    for (name, dep) in contract_dependencies(manifest) {
        if dep.get("optional").and_then(toml::Value::as_bool) == Some(true) && !named_as_dep(name) {
            features.insert(name.clone(), ());
        }
    }
    features.into_keys().collect()
}

/// Line endings as LF, so checkouts with git's `autocrlf` hash the same.
fn lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut it = bytes.iter().peekable();
    while let Some(&b) = it.next() {
        if b == b'\r' && it.peek() == Some(&&b'\n') {
            continue;
        }
        out.push(b);
    }
    out
}

/// `path` relative to `base`, with `/` separators and `..` where needed, so
/// where the checkout lives doesn't change the hash.
fn relative(base: &Path, path: &Path) -> String {
    let base: Vec<Component> = base.components().collect();
    let path: Vec<Component> = path.components().collect();
    let common = base.iter().zip(&path).take_while(|(a, b)| a == b).count();
    let ups = std::iter::repeat_n("..".to_owned(), base.len() - common);
    let rest = path[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned());
    ups.chain(rest).collect::<Vec<_>>().join("/")
}

/// Resolves `.` and `..` without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

pub(crate) struct Fnv(u64);

impl Fnv {
    pub(crate) fn new() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    pub(crate) fn finish(&self) -> [u8; 8] {
        self.0.to_le_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("near-flow-source-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Tree(dir)
        }

        fn write(&self, path: &str, text: &str) -> &Self {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
            self
        }

        fn hash(&self, package: &str) -> [u8; 8] {
            hash_crate(&self.0.join(package)).unwrap().hash
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn workspace(name: &str, crlf: bool) -> Tree {
        let nl = |s: &str| if crlf { s.replace('\n', "\r\n") } else { s.to_owned() };
        let t = Tree::new(name);
        t.write("Cargo.toml", &nl("[workspace]\nmembers = [\"c\", \"types\", \"tests\"]\n"))
            .write("Cargo.lock", "version = 4\n")
            .write(
                "c/Cargo.toml",
                &nl("[package]\nname = \"c\"\n[features]\ntrace = []\n[dependencies]\ntypes = { path = \"../types\" }\n\
                     [dev-dependencies]\ntests = { path = \"../tests\" }\n"),
            )
            .write("c/src/lib.rs", &nl("mod orders;\n"))
            .write("c/src/orders.rs", &nl("pub struct Order { pub id: u64 }\n"))
            .write("types/Cargo.toml", "[package]\nname = \"types\"\n")
            .write("types/src/lib.rs", "pub struct Id;\n")
            .write("tests/Cargo.toml", "[package]\nname = \"tests\"\n")
            .write("tests/src/lib.rs", "");
        t
    }

    #[test]
    fn two_checkouts_of_one_commit_hash_the_same() {
        let a = workspace("a", false);
        let b = workspace("b", true);
        b.write("c/src/lib.rs~", "backup").write("c/src/.DS_Store", "junk").write("c/README.md", "docs");
        assert_eq!(a.hash("c"), b.hash("c"));
    }

    #[test]
    fn a_change_outside_the_flow_changes_the_hash() {
        let a = workspace("orders", false);
        let before = a.hash("c");
        a.write("c/src/orders.rs", "pub struct Order { pub id: u64, pub fee: u128 }\n");
        assert_ne!(before, a.hash("c"), "a carried type defined elsewhere");
        let before = a.hash("c");
        a.write("types/src/lib.rs", "pub struct Id(u8);\n");
        assert_ne!(before, a.hash("c"), "a path dependency");
        let before = a.hash("c");
        a.write("Cargo.toml", "[workspace]\nmembers = []\n[profile.release]\noverflow-checks = true\n");
        assert_ne!(before, a.hash("c"), "the workspace manifest");
        let before = a.hash("c");
        a.write(".cargo/config.toml", "[build]\n");
        assert_ne!(before, a.hash("c"), "cargo config");
    }

    #[test]
    fn dev_dependencies_and_their_sources_are_not_hashed() {
        let a = workspace("dev", false);
        let before = a.hash("c");
        a.write("tests/src/lib.rs", "pub fn helper() {}\n");
        assert_eq!(before, a.hash("c"));
    }

    #[test]
    fn features_include_optional_dependencies() {
        let manifest: Toml = "[features]\ntrace = []\nx = [\"dep:hidden\"]\n[dependencies]\n\
                              hidden = { version = \"1\", optional = true }\nshown = { version = \"1\", optional = true }\n"
            .parse()
            .unwrap();
        assert_eq!(own_features(&manifest), ["shown", "trace", "x"]);
    }

    /// `dir/ws` with contract `c`, and a path dependency `dep` beside the
    /// workspace, outside its root.
    fn outside(name: &str, dir: &str) -> Tree {
        let t = Tree::new(name);
        t.write(&format!("{dir}/ws/Cargo.toml"), "[workspace]\nmembers = [\"c\"]\n")
            .write(
                &format!("{dir}/ws/c/Cargo.toml"),
                "[package]\nname = \"c\"\n[dependencies]\ndep = { path = \"../../dep\" }\n",
            )
            .write(&format!("{dir}/ws/c/src/lib.rs"), "")
            .write(&format!("{dir}/dep/Cargo.toml"), "[package]\nname = \"dep\"\n")
            .write(&format!("{dir}/dep/src/lib.rs"), "pub struct D;\n");
        t
    }

    #[test]
    fn checkouts_named_either_side_of_an_outside_dependency_hash_the_same() {
        // `aaa` sorts before `dep`, `zzz` after: the order must not depend on it.
        let (a, b) = (outside("before", "aaa"), outside("after", "zzz"));
        let (ha, hb) =
            (hash_crate(&a.0.join("aaa/ws/c")).unwrap(), hash_crate(&b.0.join("zzz/ws/c")).unwrap());
        assert_eq!(ha.hash, hb.hash);
        assert!(ha.files.iter().any(|f| f.ends_with("dep/src/lib.rs")));
    }

    #[test]
    fn a_member_uses_the_workspace_lockfile() {
        let a = workspace("lock", false);
        a.write("c/Cargo.lock", "version = 4\n# stale\n");
        let before = a.hash("c");
        a.write("Cargo.lock", "version = 4\n[[package]]\nname = \"x\"\n");
        assert_ne!(before, a.hash("c"), "the root's lockfile counts");
        let before = a.hash("c");
        a.write("c/Cargo.lock", "version = 4\n# staler\n");
        assert_eq!(before, a.hash("c"), "a member's own lockfile is ignored, as by Cargo");
    }

    #[test]
    fn target_dependencies_count_as_features_and_sources() {
        let manifest: Toml =
            "[target.'cfg(unix)'.dependencies]\nlinux = { version = \"1\", optional = true }\n"
                .parse()
                .unwrap();
        assert_eq!(own_features(&manifest), ["linux"]);
        let a = workspace("target", false);
        a.write(
            "c/Cargo.toml",
            "[package]\nname = \"c\"\n[target.'cfg(unix)'.dependencies]\ntypes = { path = \"../types\" }\n",
        );
        let before = a.hash("c");
        a.write("types/src/lib.rs", "pub struct Id(u16);\n");
        assert_ne!(before, a.hash("c"));
    }

    #[test]
    fn roots_follow_cargo() {
        let t = Tree::new("roots");
        t.write("Cargo.toml", "[workspace]\nmembers = [\"in\"]\nexclude = [\"out\"]\n")
            .write("in/Cargo.toml", "[package]\nname = \"in\"\n")
            .write("out/Cargo.toml", "[package]\nname = \"out\"\n")
            .write("elsewhere/ws/Cargo.toml", "[workspace]\n")
            .write("named/Cargo.toml", "[package]\nname = \"named\"\nworkspace = \"../elsewhere/ws\"\n");
        assert_eq!(workspace_root(&t.0.join("in")).unwrap(), t.0);
        assert_eq!(workspace_root(&t.0.join("out")).unwrap(), t.0.join("out"), "excluded");
        assert_eq!(
            workspace_root(&t.0.join("named")).unwrap(),
            t.0.join("elsewhere/ws"),
            "`package.workspace`"
        );
    }

    #[test]
    fn workspace_dependencies_resolve_in_their_own_workspace() {
        // `c` depends on `lib` in another workspace, whose `helper` is
        // `workspace = true` there.
        let t = Tree::new("own-ws");
        t.write("a/Cargo.toml", "[workspace]\nmembers = [\"c\"]\n")
            .write("a/c/Cargo.toml", "[package]\nname = \"c\"\n[dependencies]\nlib = { path = \"../../b/lib\" }\n")
            .write("a/c/src/lib.rs", "")
            .write("b/Cargo.toml", "[workspace]\nmembers = [\"lib\"]\n[workspace.dependencies]\nhelper = { path = \"helper\" }\n")
            .write("b/lib/Cargo.toml", "[package]\nname = \"lib\"\n[dependencies]\nhelper.workspace = true\n")
            .write("b/lib/src/lib.rs", "")
            .write("b/helper/Cargo.toml", "[package]\nname = \"helper\"\n")
            .write("b/helper/src/lib.rs", "pub fn h() {}\n");
        let before = t.hash("a/c");
        t.write("b/helper/src/lib.rs", "pub fn h() -> u8 { 1 }\n");
        assert_ne!(before, t.hash("a/c"));
    }

    #[test]
    fn patches_and_package_cargo_config_are_hashed() {
        let a = workspace("patch", false);
        a.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"c\"]\n[patch.crates-io]\nfork = { path = \"fork\" }\n",
        )
        .write("fork/Cargo.toml", "[package]\nname = \"fork\"\n")
        .write("fork/src/lib.rs", "");
        let before = a.hash("c");
        a.write("fork/src/lib.rs", "pub fn patched() {}\n");
        assert_ne!(before, a.hash("c"), "a `[patch]` path");
        let before = a.hash("c");
        a.write("c/.cargo/config.toml", "[build]\n");
        assert_ne!(before, a.hash("c"), "the package's own `.cargo/config.toml`");
        let before = a.hash("c");
        a.write("c/.cargo/config", "[build]\nrustflags = []\n");
        assert_ne!(before, a.hash("c"), "the extensionless `config`, which Cargo prefers");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_up_the_tree_is_walked_once() {
        let a = workspace("link", false);
        std::os::unix::fs::symlink("..", a.0.join("c/src/up")).unwrap();
        let files = hash_crate(&a.0.join("c")).unwrap().files;
        assert_eq!(files.iter().filter(|f| f.ends_with("orders.rs")).count(), 1, "{files:?}");
    }

    /// ADR 0004: two copies of this repository, at paths that sort on either
    /// side of everything in it, hash the example contract the same.
    #[test]
    fn two_copies_of_this_repository_hash_the_same() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_owned();
        let Ok(listed) =
            std::process::Command::new("git").arg("-C").arg(&repo).args(["ls-files", "-z"]).output()
        else {
            return;
        };
        let files: Vec<&str> =
            std::str::from_utf8(&listed.stdout).unwrap().split('\0').filter(|f| !f.is_empty()).collect();
        let copies = Tree::new("copies");
        for dir in ["000", "zzz"] {
            for file in &files {
                let to = copies.0.join(dir).join(file);
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                if std::fs::copy(repo.join(file), &to).is_err() {
                    return;
                }
            }
        }
        let hash = |dir: &str| hash_crate(&copies.0.join(dir).join("examples/exchange")).unwrap().hash;
        assert_eq!(hash("000"), hash("zzz"));
    }

    #[test]
    fn relative_paths_use_slashes_and_parents() {
        assert_eq!(relative(Path::new("/w/root"), Path::new("/w/root/c/src/lib.rs")), "c/src/lib.rs");
        assert_eq!(relative(Path::new("/w/root"), Path::new("/w/other/src/lib.rs")), "../other/src/lib.rs");
        assert_eq!(normalize(Path::new("/w/root/c/../types")), Path::new("/w/root/types"));
    }
}
