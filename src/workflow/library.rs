use super::manifest::Manifest;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Where a workflow folder comes from; the same name in two places keeps the user's copy
/// first, then the studio's, then the shipped one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    Shipped,
    Studio,
    User,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Origin::Shipped => "shipped",
            Origin::Studio => "studio",
            Origin::User => "user",
        }
    }
}

/// A workflow folder read: its manifest and graph, as one pipeline sees them (`for_pipeline`
/// gives the same folder seen by another pipeline; the library hands out the default one).
#[derive(Clone, Debug)]
pub struct Workflow {
    /// The folder's name: what the node stores.
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub dir: PathBuf,
    /// The manifest resolved to `pipeline` (`Manifest::resolved`).
    pub manifest: Manifest,
    /// The pipeline `manifest` and `graph` are for (empty: the manifest has none).
    pub pipeline: String,
    /// The graph of that pipeline, API format.
    pub graph: Value,
    pub origin: Origin,
    /// README.md of the folder, if any (shown in the node's help).
    pub readme: Option<String>,
    /// Fingerprint of the graph file.
    pub graph_hash: String,
    /// The folder had no manifest: it was described from the graph (`Manifest::discover`).
    pub discovered: bool,
    /// The manifest as the file says it (pipelines unresolved), and every graph file the
    /// pipelines name: file → (graph, fingerprint).
    pub file_manifest: Arc<Manifest>,
    pub graphs: Arc<BTreeMap<String, (Value, String)>>,
}

impl Workflow {
    /// This folder as pipeline `chosen` sees it (an unknown or empty choice: the default
    /// pipeline): its manifest resolved, its graph and the graph's fingerprint.
    pub fn for_pipeline(&self, chosen: &str) -> Workflow {
        let manifest = self.file_manifest.resolved(chosen);
        if manifest.pipeline == self.pipeline && manifest.workflow == self.manifest.workflow {
            let mut w = self.clone();
            w.manifest = manifest;
            return w;
        }
        let (graph, graph_hash) = self
            .graphs
            .get(&manifest.workflow)
            .cloned()
            .unwrap_or_else(|| (self.graph.clone(), self.graph_hash.clone()));
        Workflow {
            pipeline: manifest.pipeline.clone(),
            manifest,
            graph,
            graph_hash,
            ..self.clone()
        }
    }

    /// The pipelines of the folder: (name, label, description); one unnamed entry without any.
    pub fn pipelines(&self) -> Vec<(String, String, String)> {
        self.file_manifest.pipeline_list()
    }
}

/// The folders are read again after this long (a workflow added by a colleague shows up).
const REFRESH: Duration = Duration::from_secs(3);

/// The workflow folders, and what they held when last read.
pub struct Library {
    shipped: Vec<PathBuf>,
    user: PathBuf,
    studio: Vec<PathBuf>,
    /// Every folder read (a scene names a folder by its id: all of them stay reachable).
    cache: Vec<Workflow>,
    /// The catalogue: indices in `cache`, one per name (case ignored), the user's copy before
    /// the studio's before the shipped one.
    shown: Vec<usize>,
    broken: Vec<(PathBuf, String)>,
    /// What the folders looked like at the last read: a change makes the next `list` re-read.
    stamp: Vec<(PathBuf, Option<SystemTime>, u64)>,
    read_at: Option<Instant>,
    /// Bumped at every re-read that changed something.
    generation: u64,
}

impl Library {
    /// The shipped folders (install roots), the user's settings folder, the studio's variable.
    pub fn from_env() -> Library {
        let shipped = vec![std::env::current_exe().unwrap().parent().unwrap().join("../data/workflows")];
        let studio = std::env::var_os("GEAR_WORKFLOWS")
            .map(|v| std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()).collect())
            .unwrap_or_default();
        Library::new(shipped, crate::config_dir().join("workflows"), studio)
    }

    pub fn new(shipped: Vec<PathBuf>, user: PathBuf, studio: Vec<PathBuf>) -> Library {
        Library {
            shipped,
            user,
            studio,
            cache: Vec::new(),
            shown: Vec::new(),
            broken: Vec::new(),
            stamp: Vec::new(),
            read_at: None,
            generation: 0,
        }
    }

    pub fn user_dir(&self) -> &Path {
        &self.user
    }

    /// Changes with every re-read that found something different (the window rehashes then).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The catalogue: the workflows by name, one per name (user before studio before shipped).
    /// The folders are looked at again every few seconds.
    pub fn list(&mut self) -> Vec<&Workflow> {
        if self.read_at.is_none_or(|t| t.elapsed() > REFRESH) {
            self.refresh();
        }
        self.shown.iter().map(|&i| &self.cache[i]).collect()
    }

    /// Every folder read, the hidden copies included.
    pub fn all(&mut self) -> &[Workflow] {
        if self.read_at.is_none_or(|t| t.elapsed() > REFRESH) {
            self.refresh();
        }
        &self.cache
    }

    /// Folders that could not be read: (folder, why).
    pub fn errors(&self) -> &[(PathBuf, String)] {
        &self.broken
    }

    /// The workflow a node names: its folder id first (any folder, hidden copies included), then
    /// its catalogue name (the copy the catalogue shows). Never re-reads the folders (the first
    /// call reads them once).
    pub fn find(&mut self, id_or_name: &str) -> Option<&Workflow> {
        if self.read_at.is_none() {
            self.refresh();
        }
        let key = id_or_name.trim();
        if key.is_empty() {
            return None;
        }
        // by id: the user's folder before the studio's before the shipped one (a copy renamed in
        // its manifest keeps the id a scene stores)
        self.cache
            .iter()
            .filter(|w| w.id == key)
            .max_by_key(|w| w.origin)
            .or_else(|| self.shown.iter().map(|&i| &self.cache[i]).find(|w| w.name == key))
            .or_else(|| self.shown.iter().map(|&i| &self.cache[i]).find(|w| w.name.eq_ignore_ascii_case(key)))
    }

    /// Duplicates workflow `id` (shipped or the studio's) into the user's folder, `<user>/<id>`,
    /// where it can be edited. The copy is read at once and, bearing the same name, hides the
    /// original. Refused when the user already has a folder of that name.
    pub fn copy_to_user(&mut self, id: &str) -> Result<PathBuf, String> {
        let w = self.find(id).ok_or_else(|| format!("workflow “{id}” is not in the library"))?;
        let (src, origin, folder) = (w.dir.clone(), w.origin, w.id.clone());
        if origin == Origin::User {
            return Err(format!("“{id}” is already in your workflows folder ({})", src.display()));
        }
        let dst = self.user.join(&folder);
        if dst.exists() {
            return Err(format!("{} exists already", dst.display()));
        }
        std::fs::create_dir_all(&self.user).map_err(|e| format!("{}: {e}", self.user.display()))?;
        let tmp = self.user.join(format!("{folder}.tmp"));
        if tmp.exists() {
            return Err("A copy is already in progress. Check the temporary folder.".into());
        }
        copy_dir(&src, &tmp)?;
        std::fs::rename(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        self.refresh();
        Ok(dst)
    }

    /// Looks at the folders now; re-reads them when anything changed since the last read.
    pub fn refresh(&mut self) {
        self.read_at = Some(Instant::now());
        let stamp = self.stamp_now();
        if stamp == self.stamp && !self.cache.is_empty() {
            return;
        }
        let mut all: Vec<Workflow> = Vec::new();
        let mut broken = Vec::new();
        let folders: Vec<(PathBuf, Origin)> = self
            .shipped
            .iter()
            .map(|d| (d.clone(), Origin::Shipped))
            .chain(self.studio.iter().map(|d| (d.clone(), Origin::Studio)))
            .chain(std::iter::once((self.user.clone(), Origin::User)))
            .collect();
        for (root, origin) in folders {
            let (ok, bad) = scan_dir(&root, origin);
            all.extend(ok);
            broken.extend(bad);
        }
        // by name (case ignored), the user's copy first, then the studio's, then the shipped one;
        // the catalogue shows the first of each name, every folder stays reachable by its id
        all.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then(b.origin.cmp(&a.origin))
                .then(a.id.cmp(&b.id))
        });
        let mut shown = Vec::new();
        let mut last: Option<String> = None;
        for (i, w) in all.iter().enumerate() {
            let name = w.name.to_lowercase();
            if last.as_deref() != Some(name.as_str()) {
                shown.push(i);
                last = Some(name);
            }
        }
        let changed = all.len() != self.cache.len()
            || all.iter().zip(&self.cache).any(|(a, b)| {
                a.id != b.id
                    || a.graphs.iter().map(|(n, (_, h))| (n, h)).ne(b.graphs.iter().map(|(n, (_, h))| (n, h)))
                    || a.file_manifest != b.file_manifest
                    || a.dir != b.dir
            });
        if changed || broken != self.broken {
            self.generation += 1;
        }
        self.cache = all;
        self.shown = shown;
        self.broken = broken;
        self.stamp = stamp;
    }

    /// The folders' state: each workflow folder's manifest and graph files (modification time,
    /// size); a pipeline's graph may be any `.json` of the folder.
    fn stamp_now(&self) -> Vec<(PathBuf, Option<SystemTime>, u64)> {
        let mut v = Vec::new();
        for root in self.shipped.iter().chain(self.studio.iter()).chain(std::iter::once(&self.user)) {
            for dir in subfolders(root) {
                let mut files: Vec<PathBuf> = vec![dir.join("manifest.toml")];
                let mut jsons: Vec<PathBuf> = std::fs::read_dir(&dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")))
                    .collect();
                jsons.sort();
                files.extend(jsons);
                for p in files {
                    let meta = std::fs::metadata(&p).ok();
                    v.push((p, meta.as_ref().and_then(|m| m.modified().ok()), meta.map(|m| m.len()).unwrap_or(0)));
                }
            }
        }
        v
    }

    /// Puts a graph the user dropped or chose into a new folder of the user's workflows,
    /// `<user>/<stem>` (a free name: `<stem>_2`… when taken), as `workflow.json` in the API
    /// format, with the original file kept beside it when it was another format
    /// (`original`: its name and bytes). The folder is read at once (no manifest: described from
    /// the graph). Returns the folder's id.
    pub fn import_graph(&mut self, stem: &str, graph: &Value, original: Option<(&str, &[u8])>) -> Result<String, String> {
        let graph = super::import::frames(graph.clone())?;
        let base: String = stem
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect();
        let base = base.trim_matches(['_', '-', '.']).to_string();
        let base = if base.is_empty() { "workflow".to_string() } else { base };
        std::fs::create_dir_all(&self.user).map_err(|e| format!("{}: {e}", self.user.display()))?;
        // a free id: not a folder of the user's, nor the id of a shipped or studio workflow (a
        // user folder of that id would stand in for it in every scene)
        self.refresh();
        let mut id = base.clone();
        let mut k = 2;
        while self.user.join(&id).exists() || self.cache.iter().any(|w| w.id.eq_ignore_ascii_case(&id)) {
            id = format!("{base}_{k}");
            k += 1;
        }
        let dst = self.user.join(&id);
        let tmp = self.user.join(format!("{id}.tmp"));
        if tmp.exists() {
            return Err("A copy is already in progress. Check the temporary folder.".into());
        }
        std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let text = serde_json::to_string_pretty(&graph).map_err(|e| e.to_string())?;
        std::fs::write(tmp.join("workflow.json"), text).map_err(|e| format!("{}: {e}", tmp.join("workflow.json").display()))?;
        if let Some((name, bytes)) = original {
            let keep = Path::new(name)
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_else(|| "original.json".into());
            let keep = if keep.eq_ignore_ascii_case("workflow.json") {
                "original.json".into()
            } else {
                keep
            };
            std::fs::write(tmp.join(&keep), bytes).map_err(|e| format!("{}: {e}", tmp.join(&keep).display()))?;
        }
        std::fs::rename(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        self.refresh();
        Ok(id)
    }
}

fn subfolders(root: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    v.sort();
    v
}

/// Copies a folder and everything in it.
fn copy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    for e in std::fs::read_dir(src).map_err(|e| format!("{}: {e}", src.display()))? {
        let e = e.map_err(|e| format!("{}: {e}", src.display()))?;
        let to = dst.join(e.file_name());
        if e.path().is_dir() {
            copy_dir(&e.path(), &to)?;
        } else {
            std::fs::copy(e.path(), &to).map_err(|e| format!("{}: {e}", to.display()))?;
        }
    }
    Ok(())
}

/// The workflow folders of `root`: the ones that read, and the broken ones with their error.
pub fn scan_dir(root: &Path, origin: Origin) -> (Vec<Workflow>, Vec<(PathBuf, String)>) {
    let (mut ok, mut bad) = (Vec::new(), Vec::new());
    for dir in subfolders(root) {
        // a folder without a graph is not a workflow (notes, an empty folder)
        if dir.extension().is_some_and(|e| e == "tmp") {
            continue;
        }
        if !dir.join("manifest.toml").is_file() && !dir.join("workflow.json").is_file() {
            continue;
        }
        match load_folder(&dir, origin) {
            Ok(w) => ok.push(w),
            Err(e) => bad.push((dir, e)),
        }
    }
    (ok, bad)
}

fn hash_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// Reads one workflow folder: its manifest (or the graph alone, described by `discover`) and
/// its graph in API format.
pub fn load_folder(dir: &Path, origin: Origin) -> Result<Workflow, String> {
    let id = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let manifest_path = dir.join("manifest.toml");
    let (mut manifest, discovered) = if manifest_path.is_file() {
        let text = std::fs::read_to_string(&manifest_path).map_err(|e| format!("manifest.toml: {e}"))?;
        (Manifest::parse(&text)?, false)
    } else {
        (
            Manifest {
                name: id.clone(),
                ..Manifest::default()
            },
            true,
        )
    };
    // every graph file the pipelines name, each read once
    let mut graphs: BTreeMap<String, (Value, String)> = BTreeMap::new();
    for file in manifest.graph_files() {
        // (an empty name is `check()`'s to report, as a missing graph file)
        if !file.trim().is_empty() && !super::manifest::graph_file_is_safe(&file) {
            return Err(format!("{file}: this graph file leaves the workflow's folder"));
        }
        let graph_path = dir.join(&file);
        let graph_bytes = std::fs::read(&graph_path).map_err(|e| format!("{file}: {e}"))?;
        let graph: Value = serde_json::from_slice(&graph_bytes).map_err(|e| format!("{file}: not valid JSON ({e})"))?;
        let Some(obj) = graph.as_object() else {
            return Err(format!("{file}: the API format is expected (an object of nodes)"));
        };
        if obj.contains_key("nodes") && obj.contains_key("links") {
            return Err(format!(
                "{file}: this is the UI format; export the graph with Workflow > Export (API), or import the file with a local server running"
            ));
        }
        if obj.values().any(|n| n.get("class_type").is_none()) {
            return Err(format!("{file}: every node needs a class_type (API format)"));
        }
        graphs.insert(file, (graph, hash_hex(&graph_bytes)));
    }
    if discovered {
        let (graph, _) = graphs.get_mut(&manifest.workflow).unwrap();
        *graph = super::import::frames(graph.take())?;
        manifest = Manifest::discover(graph, &id);
    }
    // the manifest's nodes must be in the graph, for every pipeline
    let names: Vec<String> = manifest.pipeline_list().into_iter().map(|(n, _, _)| n).collect();
    for pname in &names {
        let m = manifest.resolved(pname);
        let obj = graphs[&m.workflow].0.as_object().expect("checked above");
        let at = if pname.is_empty() {
            String::new()
        } else {
            format!("pipeline “{pname}”: ")
        };
        for i in &m.inputs {
            if obj.get(&i.node).is_none() {
                return Err(format!(
                    "manifest.toml: {at}input “{}” names node {} which is not in {}",
                    i.name, i.node, m.workflow
                ));
            }
        }
        for o in &m.outputs {
            if obj.get(&o.node).is_none() {
                return Err(format!("manifest.toml: {at}output node {} is not in {}", o.node, m.workflow));
            }
        }
        for p in &m.params {
            if obj.get(&p.node).is_none() {
                return Err(format!(
                    "manifest.toml: {at}param “{}” names node {} which is not in {}",
                    p.name, p.node, m.workflow
                ));
            }
        }
        for (what, nf) in [("length", &m.frames.length), ("rate", &m.frames.rate)] {
            if let Some(nf) = nf.as_ref().filter(|nf| obj.get(&nf.node).is_none()) {
                return Err(format!(
                    "manifest.toml: {at}frames.{what} names node {} which is not in {}",
                    nf.node, m.workflow
                ));
            }
        }
    }
    let readme = std::fs::read_to_string(dir.join("README.md")).ok().filter(|s| !s.trim().is_empty());
    let resolved = manifest.resolved("");
    let (graph, graph_hash) = graphs[&resolved.workflow].clone();
    Ok(Workflow {
        id,
        name: manifest.name.clone(),
        description: manifest.description.clone(),
        version: manifest.version.clone(),
        dir: dir.to_path_buf(),
        graph_hash,
        pipeline: resolved.pipeline.clone(),
        manifest: resolved,
        graph,
        origin,
        readme,
        discovered,
        file_manifest: Arc::new(manifest),
        graphs: Arc::new(graphs),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::manifest::tests::{exported_graph, README_EXAMPLE};

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_workflows_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub(crate) fn write_folder(root: &Path, id: &str, manifest: Option<&str>, graph: &Value) -> PathBuf {
        let d = root.join(id);
        std::fs::create_dir_all(&d).unwrap();
        if let Some(m) = manifest {
            std::fs::write(d.join("manifest.toml"), m).unwrap();
        }
        std::fs::write(d.join("workflow.json"), serde_json::to_vec_pretty(graph).unwrap()).unwrap();
        d
    }

    /// The README's graph for its manifest: the nodes it names.
    fn readme_graph() -> Value {
        serde_json::json!({
            "2": {"class_type": "LTXICLoRALoaderModelOnly", "inputs": {"strength_model": 1.0}},
            "7": {"class_type": "PrimitiveStringMultiline", "inputs": {"value": ""}},
            "10": {"class_type": "LTXVLoadEXRSequence", "inputs": {"path": ""}},
            "20": {"class_type": "RandomNoise", "inputs": {"noise_seed": 1}},
            "30": {"class_type": "Tiler", "inputs": {"tile_size": "HD"}},
            "48": {"class_type": "LTXVHDRDecodePostprocess", "inputs": {"output_dir": ""}}
        })
    }

    /// Shipped, studio and user folders; the same name keeps the user's copy; a broken folder
    /// is reported, not fatal; a folder without a manifest is discovered.
    #[test]
    fn folders_precedence_and_errors() {
        let root = temp("lib");
        let (shipped, studio, user) = (root.join("shipped"), root.join("studio"), root.join("user"));
        write_folder(&shipped, "ltx_deblur", Some(README_EXAMPLE), &readme_graph());
        write_folder(
            &studio,
            "deblur_studio",
            Some(&README_EXAMPLE.replace("version = \"1.0\"", "version = \"2.0\"")),
            &readme_graph(),
        );
        write_folder(
            &user,
            "my_deblur",
            Some(&README_EXAMPLE.replace("version = \"1.0\"", "version = \"3.0\"")),
            &readme_graph(),
        );
        // the same name in another case: hidden from the catalogue, there by its id
        write_folder(
            &studio,
            "deblur_lower",
            Some(&README_EXAMPLE.replace("name = \"LTX Deblur\"", "name = \"ltx deblur\"")),
            &readme_graph(),
        );
        // the shipped folder's id copied by the user and renamed: the user's copy wins by id
        write_folder(
            &user,
            "ltx_deblur",
            Some(
                &README_EXAMPLE
                    .replace("name = \"LTX Deblur\"", "name = \"My Deblur\"")
                    .replace("version = \"1.0\"", "version = \"9.0\""),
            ),
            &readme_graph(),
        );
        write_folder(&shipped, "exported", None, &exported_graph());
        write_folder(&shipped, "broken", Some("format = 1\n"), &exported_graph());
        write_folder(&shipped, "ui_format", None, &serde_json::json!({"nodes": [], "links": []}));
        std::fs::create_dir_all(shipped.join("notes_only")).unwrap();
        let mut lib = Library::new(vec![shipped.clone(), root.join("missing")], user.clone(), vec![studio.clone()]);
        let names: Vec<(String, String, Origin)> = lib.list().iter().map(|w| (w.name.clone(), w.version.clone(), w.origin)).collect();
        assert_eq!(
            names,
            [
                ("exported".to_string(), String::new(), Origin::Shipped),
                ("LTX Deblur".to_string(), "3.0".to_string(), Origin::User),
                ("My Deblur".to_string(), "9.0".to_string(), Origin::User)
            ],
            "by name, case ignored"
        );
        assert_eq!(lib.find("my_deblur").map(|w| w.version.as_str()), Some("3.0"));
        assert_eq!(
            lib.find("LTX Deblur").map(|w| w.id.as_str()),
            Some("my_deblur"),
            "by name: the user's copy"
        );
        assert_eq!(
            lib.find("ltx_deblur").map(|w| (w.version.as_str(), w.origin)),
            Some(("9.0", Origin::User)),
            "by id, the user's copy before the shipped one"
        );
        assert!(
            lib.all().iter().any(|w| w.id == "ltx_deblur" && w.origin == Origin::Shipped),
            "the shipped one is still there"
        );
        assert!(lib.list().iter().any(|w| w.name == "My Deblur"));
        assert_eq!(lib.find("deblur_studio").map(|w| w.version.as_str()), Some("2.0"));
        assert_eq!(
            lib.find("deblur_lower").map(|w| w.name.as_str()),
            Some("ltx deblur"),
            "hidden from the catalogue, there by its id"
        );
        assert_eq!(
            lib.find("ltx deblur").map(|w| w.id.as_str()),
            Some("my_deblur"),
            "a name in another case: the catalogue's copy"
        );
        assert_eq!(lib.all().len(), 6);
        let ex = lib.find("exported").unwrap();
        assert!(ex.discovered && ex.manifest.params.len() == 4 && ex.manifest.inputs[0].node == "10");
        let errors: Vec<String> = lib
            .errors()
            .iter()
            .map(|(p, e)| format!("{}: {e}", p.file_name().unwrap().to_string_lossy()))
            .collect();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors.iter().any(|e| e.starts_with("broken: manifest.toml: name")), "{errors:?}");
        assert!(
            errors.iter().any(|e| e.starts_with("ui_format:") && e.contains("Export (API)")),
            "{errors:?}"
        );
        // a change on disk is seen at the next refresh, and bumps the generation
        let g = lib.generation();
        std::fs::write(
            user.join("my_deblur").join("manifest.toml"),
            README_EXAMPLE.replace("version = \"1.0\"", "version = \"4.0\""),
        )
        .unwrap();
        lib.refresh();
        assert_eq!(lib.find("my_deblur").map(|w| w.version.as_str()), Some("4.0"));
        assert!(lib.generation() > g);
        let g = lib.generation();
        lib.refresh();
        assert_eq!(lib.generation(), g, "nothing changed");
        // a shipped workflow copied to the user's folder: read at once, it hides the original
        write_folder(
            &shipped,
            "ltx_other",
            Some(&README_EXAMPLE.replace("LTX Deblur", "LTX Other")),
            &readme_graph(),
        );
        std::fs::write(shipped.join("ltx_other").join("README.md"), "notes").unwrap();
        lib.refresh();
        assert_eq!(lib.find("LTX Other").map(|w| w.origin), Some(Origin::Shipped));
        let dst = lib.copy_to_user("ltx_other").unwrap();
        assert_eq!(dst, user.join("ltx_other"));
        assert!(dst.join("README.md").is_file() && dst.join("workflow.json").is_file());
        assert_eq!(
            lib.find("ltx_other").map(|w| (w.origin, w.dir.clone())),
            Some((Origin::User, dst.clone()))
        );
        assert!(lib.copy_to_user("ltx_other").unwrap_err().contains("already"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Each setting must name a node in that variant's own graph.
    #[test]
    fn shipped_presets_load() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("data").join("workflows");
        let (ok, bad) = scan_dir(&root, Origin::Shipped);
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!(ok.len(), 18);
        let user = tempfile::tempdir().unwrap();
        let mut lib = Library::new(vec![root], user.path().to_owned(), vec![]);
        let names: Vec<_> = lib.list().iter().map(|w| w.name.to_lowercase()).collect();
        assert_eq!(names.len(), ok.len(), "a duplicate name hides a shipped workflow");
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        for w in &ok {
            let name = w.name.to_lowercase();
            assert!(!matches!(name.as_str(), "matte" | "erase"));
            assert_eq!(lib.find(&name).unwrap().id, w.id);
        }
        use crate::workflow::manifest::{Encoding, FileKind};
        let deblur = ok.iter().find(|w| w.id == "ltx_deblur").expect("ltx_deblur");
        assert_eq!(
            deblur.pipelines().iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>(),
            ["hdr_files", "sdr_files"]
        );
        assert_eq!(deblur.pipeline, "hdr_files", "the default pipeline");
        assert_eq!(ok.iter().map(|w| w.pipelines().len()).sum::<usize>(), 33);
        assert_eq!(ok.iter().filter(|w| w.id.starts_with("ltx_")).count(), 12);
        assert_eq!(
            ok.iter().filter(|w| w.id.starts_with("ltx_")).map(|w| w.pipelines().len()).sum::<usize>(),
            22
        );
        for w in &ok {
            assert!(w.readme.is_some());
            for (name, _, _) in w.pipelines() {
                let variant = w.for_pipeline(&name);
                let g = &variant.graph;
                let m = &variant.manifest;
                let mut classes: Vec<_> = g.as_object().unwrap().values().map(|v| v["class_type"].as_str().unwrap()).collect();
                classes.sort_unstable();
                classes.dedup();
                assert!(!classes.contains(&"LoadVideo") && !classes.contains(&"GetVideoComponents"));
                let mut required = m.server.nodes.clone();
                required.sort();
                assert_eq!(classes, required, "{} {name}", w.id);
                let input = &m.inputs[0];
                if !w.id.starts_with("ltx_") {
                    assert!(m.is_still());
                    assert_eq!(input.kind, FileKind::Image);
                    assert_eq!(g[&input.node]["class_type"], "LoadImage");
                    for file in m.server.models.iter().chain(m.server.alternates.values().flatten()) {
                        assert_eq!(m.server.releases[file], "unknown");
                    }
                    let saved = super::Manifest::parse(&w.file_manifest.to_toml()).unwrap();
                    assert_eq!(saved, *w.file_manifest);
                    continue;
                }
                assert_eq!(input.kind, FileKind::ExrSequence);
                assert_eq!(input.field, "path");
                let loader = &g[&input.node];
                assert_eq!(loader["class_type"], "LTXVLoadEXRSequence");
                assert_eq!(loader["inputs"]["trim_to_8k1"], true);
                if name == "sdr_files" || w.id == "ltx_sdr_to_hdr" {
                    assert_eq!(input.encoding, Encoding::Srgb);
                    assert_eq!(loader["inputs"]["color_space"], "acescct");
                    assert_eq!(g["conditioning"]["inputs"]["frame_rate"], serde_json::json!([input.node, 1]));
                }
            }
        }
        assert_eq!(deblur.manifest.inputs[0].encoding, Encoding::Acescg);
        let sdr = deblur.for_pipeline("sdr_files");
        assert_eq!(sdr.manifest.inputs[0].encoding, Encoding::Srgb);
        assert_eq!(
            sdr.manifest.outputs[0].encoding,
            Encoding::Srgb,
            "an SDR graph's frames come back as sRGB codes"
        );
        assert_ne!(sdr.graph_hash, deblur.graph_hash);
        let hdr_files = deblur.for_pipeline("hdr_files");
        assert_eq!(hdr_files.manifest.inputs[0].kind, FileKind::ExrSequence);
        assert!(hdr_files.graph.get("exr").is_some() && hdr_files.manifest.param("stream_bits").is_none());
        let sdr_files = deblur.for_pipeline("sdr_files");
        assert_eq!(
            (sdr_files.manifest.inputs[0].kind, sdr_files.manifest.outputs[0].kind),
            (FileKind::ExrSequence, FileKind::PngSequence)
        );
        assert!(sdr_files.graph.get("exr").is_some());
        // the trained prompt convention wraps the scene the user writes
        let scene = deblur.manifest.param("scene").expect("scene");
        assert!(scene.template.contains("DEBLUR {}"), "{}", scene.template);
        assert!(deblur.manifest.param("strength").is_some_and(|p| p.hidden));
        assert_eq!(
            deblur.manifest.shown_params(&[]).iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["scene", "seed"]
        );
        let colorize = ok.iter().find(|w| w.id == "ltx_colorize").expect("ltx_colorize");
        assert_eq!(colorize.pipeline, "sdr_files", "a colour model: display frames by default");
        assert!(colorize.manifest.param("colours").is_some_and(|p| p.template.contains("{scene}")));
        let s2h = ok.iter().find(|w| w.id == "ltx_sdr_to_hdr").expect("ltx_sdr_to_hdr");
        assert_eq!(s2h.pipelines().iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>(), ["hdr_files"]);
        assert_eq!(
            (s2h.pipeline.as_str(), s2h.manifest.inputs[0].kind, s2h.manifest.inputs[0].encoding),
            ("hdr_files", FileKind::ExrSequence, Encoding::Srgb)
        );
        assert_eq!(s2h.manifest.outputs[0].encoding, Encoding::Acescg, "SDR in, HDR out");
        assert_eq!(s2h.for_pipeline("hdr_files").manifest.inputs[0].kind, FileKind::ExrSequence);
        assert_eq!(s2h.graph["acescct"]["inputs"]["image"], serde_json::json!(["exr", 0]));
        assert_eq!(s2h.graph["acescct"]["inputs"]["source"], "sRGB");
        // the subject's matte: display frames in, the matte back as it is, no prompt to write
        let alpha = ok.iter().find(|w| w.id == "ltx_alpha_gen").expect("ltx_alpha_gen");
        assert_eq!(alpha.manifest.name, "Alpha Gen");
        assert_eq!(alpha.pipelines().iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>(), ["sdr_files"]);
        assert_eq!(
            (alpha.manifest.inputs[0].encoding, alpha.manifest.outputs[0].encoding),
            (Encoding::Srgb, Encoding::Matte)
        );
        assert_eq!(alpha.for_pipeline("sdr_files").manifest.outputs[0].encoding, Encoding::Matte);
        assert_eq!(
            alpha.manifest.shown_params(&[]).iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["seed"]
        );
        assert!(alpha.manifest.server.models.iter().any(|m| m.contains("alpha-gen")));
    }

    /// A graph dropped on the canvas: a new folder in the user's workflows (a free name), read at
    /// once from the graph alone, the original kept beside the API-format graph when given.
    #[test]
    fn import_graph_makes_a_user_folder() {
        let root = temp("import");
        // a shipped workflow of that very id: the dropped one must not take its place in every scene
        let shipped = root.join("shipped");
        write_folder(&shipped, "ltx_deblur", Some(README_EXAMPLE), &readme_graph());
        let mut lib = Library::new(vec![shipped], root.join("user"), Vec::new());
        let clash = lib.import_graph("ltx_deblur", &exported_graph(), None).unwrap();
        assert_eq!(clash, "ltx_deblur_2", "a free id beside the shipped one");
        assert_eq!(
            lib.find("ltx_deblur").map(|w| w.origin),
            Some(Origin::Shipped),
            "the shipped one still answers for its id"
        );
        let id = lib.import_graph("My Deblur v2", &exported_graph(), None).unwrap();
        assert_eq!(id, "My_Deblur_v2");
        let w = lib.find(&id).expect("read at once");
        assert!(w.discovered && w.origin == Origin::User);
        assert_eq!(w.manifest.inputs[0].node, "10");
        assert!(w.dir.join("workflow.json").is_file());
        // the same name again: a free folder name; the original file kept
        let id2 = lib
            .import_graph("My Deblur v2", &exported_graph(), Some(("My Deblur v2.json", b"{\"nodes\": []}")))
            .unwrap();
        assert_eq!(id2, format!("{id}_2"));
        assert!(root.join("user").join(&id2).join("My Deblur v2.json").is_file());
        assert_eq!(
            lib.list().len(),
            4,
            "the shipped one, the dropped one beside it, and the two named imports"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_nodes_must_exist() {
        let root = temp("nodes");
        write_folder(
            &root,
            "wf",
            Some(README_EXAMPLE),
            &serde_json::json!({"1": {"class_type": "X", "inputs": {}}}),
        );
        let e = load_folder(&root.join("wf"), Origin::User).unwrap_err();
        assert!(e.contains("input “A” names node 10"), "{e}");
        assert!(Library::from_env().user_dir().ends_with("workflows"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
