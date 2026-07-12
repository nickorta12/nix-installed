use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anstyle::{AnsiColor, Style};
use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgGroup, Parser};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

#[derive(Debug, Parser)]
#[command(
    name = "nix-installed",
    version,
    about = "Search the closure of the current NixOS system"
)]
#[command(group(
    ArgGroup::new("relationship")
        .args(["requires", "required_by"])
        .multiple(false)
))]
#[command(group(
    ArgGroup::new("search_mode")
        .args(["whole", "regex"])
        .multiple(false)
))]
pub struct Cli {
    /// Case-insensitive text to search in package names, versions, and store paths
    pub query: String,

    /// Show packages required by the matched package(s)
    #[arg(long)]
    pub requires: bool,

    /// Show installed packages that require the matched package(s)
    #[arg(long)]
    pub required_by: bool,

    /// Restrict relationship output to direct graph edges
    #[arg(long, requires = "relationship")]
    pub direct: bool,

    /// Include full Nix store paths in output
    #[arg(short, long)]
    pub path: bool,

    /// Match only a complete package name, version, basename, or store path
    #[arg(short, long)]
    pub whole: bool,

    /// Interpret the query as a case-insensitive regular expression
    #[arg(long)]
    pub regex: bool,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct NixPathInfo {
    store_dir: String,
    info: BTreeMap<String, StorePathInfo>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct StorePathInfo {
    references: Vec<String>,
    #[allow(dead_code)]
    nar_size: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
struct CachedPathInfo {
    current_system: String,
    path_info: NixPathInfo,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct StorePath {
    basename: String,
    path: String,
    name: String,
    version: Option<String>,
    references: Vec<String>,
}

impl StorePath {
    fn new(store_dir: &str, basename: String, info: StorePathInfo) -> Self {
        let path = format!("{store_dir}/{basename}");
        let (_, package) = split_hash(&basename);
        let (name, version) = split_name_version(package);
        let name = name.to_owned();
        let version = version.map(str::to_owned);

        Self {
            basename,
            path,
            name,
            version,
            references: info.references,
        }
    }

    fn searchable_text(&self) -> String {
        format!(
            "{} {} {} {}",
            self.name,
            self.version.as_deref().unwrap_or(""),
            self.basename,
            self.path
        )
    }

    fn searchable_fields(&self) -> [&str; 4] {
        [
            &self.name,
            self.version.as_deref().unwrap_or(""),
            &self.basename,
            &self.path,
        ]
    }

    fn version_text(&self) -> &str {
        self.version.as_deref().unwrap_or("<none>")
    }
}

#[derive(Debug)]
struct StoreGraph {
    paths: BTreeMap<String, StorePath>,
    reverse_references: BTreeMap<String, BTreeSet<String>>,
}

impl StoreGraph {
    fn from_path_info(path_info: NixPathInfo) -> Self {
        let paths: BTreeMap<_, _> = path_info
            .info
            .into_iter()
            .map(|(basename, info)| {
                let path = StorePath::new(&path_info.store_dir, basename, info);
                (path.basename.clone(), path)
            })
            .collect();

        let mut reverse_references: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (basename, path) in &paths {
            for reference in &path.references {
                if reference != basename && paths.contains_key(reference) {
                    reverse_references
                        .entry(reference.clone())
                        .or_default()
                        .insert(basename.clone());
                }
            }
        }

        Self {
            paths,
            reverse_references,
        }
    }

    fn search(&self, query: &SearchMode) -> Vec<&StorePath> {
        self.sorted_paths()
            .filter(|path| query.matches(path))
            .collect()
    }

    fn direct_requires(&self, roots: &BTreeSet<String>) -> BTreeSet<String> {
        roots
            .iter()
            .filter_map(|basename| self.paths.get(basename))
            .flat_map(|path| path.references.iter())
            .filter(|reference| !roots.contains(*reference) && self.paths.contains_key(*reference))
            .cloned()
            .collect()
    }

    fn transitive_requires(&self, roots: &BTreeSet<String>) -> BTreeSet<String> {
        self.walk(roots, |graph, basename| {
            graph
                .paths
                .get(basename)
                .map(|path| path.references.iter().cloned().collect())
                .unwrap_or_default()
        })
    }

    fn direct_required_by(&self, roots: &BTreeSet<String>) -> BTreeSet<String> {
        roots
            .iter()
            .filter_map(|basename| self.reverse_references.get(basename))
            .flat_map(|references| references.iter())
            .filter(|reference| !roots.contains(*reference))
            .cloned()
            .collect()
    }

    fn transitive_required_by(&self, roots: &BTreeSet<String>) -> BTreeSet<String> {
        self.walk(roots, |graph, basename| {
            graph
                .reverse_references
                .get(basename)
                .map(|references| references.iter().cloned().collect())
                .unwrap_or_default()
        })
    }

    fn paths_for(&self, basenames: &BTreeSet<String>) -> Vec<&StorePath> {
        let mut paths: Vec<_> = basenames
            .iter()
            .filter_map(|basename| self.paths.get(basename))
            .collect();
        paths.sort_by_key(|path| (&path.name, path.version_text(), &path.path));
        paths
    }

    fn sorted_paths(&self) -> impl Iterator<Item = &StorePath> {
        let mut paths: Vec<_> = self.paths.values().collect();
        paths.sort_by_key(|path| (&path.name, path.version_text(), &path.path));
        paths.into_iter()
    }

    fn walk<F>(&self, roots: &BTreeSet<String>, next: F) -> BTreeSet<String>
    where
        F: Fn(&Self, &str) -> Vec<String>,
    {
        let mut seen = roots.clone();
        let mut output = BTreeSet::new();
        let mut queue: VecDeque<_> = roots.iter().cloned().collect();

        while let Some(current) = queue.pop_front() {
            for neighbor in next(self, &current) {
                if !self.paths.contains_key(&neighbor) || !seen.insert(neighbor.clone()) {
                    continue;
                }
                output.insert(neighbor.clone());
                queue.push_back(neighbor);
            }
        }

        output
    }
}

pub fn run() -> Result<()> {
    run_with(Cli::parse())
}

fn run_with(cli: Cli) -> Result<()> {
    let query = SearchMode::new(&cli)?;
    let graph = load_current_system_graph()?;
    let matches = graph.search(&query);

    if matches.is_empty() {
        bail!("No installed paths matched '{}'", cli.query);
    }

    let roots: BTreeSet<_> = matches.iter().map(|path| path.basename.clone()).collect();

    if cli.requires || cli.required_by {
        print_paths("MATCHES", matches, cli.path);

        let related = if cli.requires && cli.direct {
            graph.direct_requires(&roots)
        } else if cli.requires {
            graph.transitive_requires(&roots)
        } else if cli.direct {
            graph.direct_required_by(&roots)
        } else {
            graph.transitive_required_by(&roots)
        };

        println!();

        let title = match (cli.requires, cli.direct) {
            (true, true) => "DIRECT REQUIREMENTS",
            (true, false) => "TRANSITIVE REQUIREMENTS",
            (false, true) => "DIRECT REVERSE REQUIREMENTS",
            (false, false) => "TRANSITIVE REVERSE REQUIREMENTS",
        };

        print_paths(title, graph.paths_for(&related), cli.path);
    } else {
        print_paths("MATCHES", matches, cli.path);
    }

    Ok(())
}

#[derive(Debug)]
enum SearchMode {
    Contains(String),
    Whole(String),
    Regex(Regex),
}

impl SearchMode {
    fn new(cli: &Cli) -> Result<Self> {
        if cli.regex {
            let regex = RegexBuilder::new(&cli.query)
                .case_insensitive(true)
                .build()
                .with_context(|| format!("invalid regex '{}'", cli.query))?;
            Ok(Self::Regex(regex))
        } else if cli.whole {
            Ok(Self::Whole(cli.query.to_lowercase()))
        } else {
            Ok(Self::Contains(cli.query.to_lowercase()))
        }
    }

    fn matches(&self, path: &StorePath) -> bool {
        match self {
            Self::Contains(query) => path.searchable_text().to_lowercase().contains(query),
            Self::Whole(query) => path
                .searchable_fields()
                .iter()
                .any(|field| field.to_lowercase() == *query),
            Self::Regex(regex) => path
                .searchable_fields()
                .iter()
                .any(|field| regex.is_match(field)),
        }
    }
}

fn load_current_system_graph() -> Result<StoreGraph> {
    let path_info = load_current_system_path_info()?;

    Ok(StoreGraph::from_path_info(path_info))
}

fn load_current_system_path_info() -> Result<NixPathInfo> {
    let current_system =
        fs::read_link("/run/current-system").context("failed to read /run/current-system link")?;

    if let Some(cache_dir) = cache_dir() {
        if let Some(path_info) = read_cached_path_info(&cache_dir, &current_system)? {
            return Ok(path_info);
        }

        let path_info = fetch_current_system_path_info(&current_system)?;
        let _ = write_cached_path_info(&cache_dir, &current_system, &path_info);
        return Ok(path_info);
    }

    fetch_current_system_path_info(&current_system)
}

fn fetch_current_system_path_info(current_system: &Path) -> Result<NixPathInfo> {
    let output = Command::new("nix")
        .args(["path-info", "-r", "--json", "--json-format", "2"])
        .arg(current_system)
        .output()
        .context("failed to run nix path-info")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "nix path-info exited with {}\n{}",
            output.status,
            stderr.trim()
        ));
    }

    let path_info: NixPathInfo =
        serde_json::from_slice(&output.stdout).context("failed to parse nix path-info JSON")?;

    Ok(path_info)
}

fn read_cached_path_info(cache_dir: &Path, current_system: &Path) -> Result<Option<NixPathInfo>> {
    let cache = match fs::read(cache_path(cache_dir)) {
        Ok(cache) => cache,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("failed to read current system cache"),
    };

    let cache: CachedPathInfo = match serde_json::from_slice(&cache) {
        Ok(cache) => cache,
        Err(_) => return Ok(None),
    };

    if cache.current_system == cache_key(current_system) {
        Ok(Some(cache.path_info))
    } else {
        Ok(None)
    }
}

fn write_cached_path_info(
    cache_dir: &Path,
    current_system: &Path,
    path_info: &NixPathInfo,
) -> Result<()> {
    fs::create_dir_all(cache_dir).context("failed to create nix-installed cache directory")?;

    let cache = CachedPathInfo {
        current_system: cache_key(current_system),
        path_info: NixPathInfo {
            store_dir: path_info.store_dir.clone(),
            info: path_info.info.clone(),
        },
    };
    let output = serde_json::to_vec(&cache).context("failed to serialize current system cache")?;
    let cache_path = cache_path(cache_dir);
    let temp_path = cache_dir.join("current-system-path-info.json.tmp");

    fs::write(&temp_path, output).context("failed to write current system cache")?;
    fs::rename(temp_path, cache_path).context("failed to update current system cache")?;

    Ok(())
}

fn cache_dir() -> Option<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|path| !path.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })
        .map(|cache_home| cache_home.join("nix-installed"))
}

fn cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("current-system-path-info.json")
}

fn cache_key(current_system: &Path) -> String {
    current_system.as_os_str().to_string_lossy().into_owned()
}

fn print_paths<'a>(title: &str, paths: impl IntoIterator<Item = &'a StorePath>, show_path: bool) {
    let mut paths: Vec<_> = paths.into_iter().collect();
    paths.sort_by_key(|path| (&path.name, path.version_text(), &path.path));

    println!("{title}");

    if paths.is_empty() {
        println!("No related installed paths found");
        return;
    }

    let name_width = paths.iter().map(|path| path.name.len()).max().unwrap_or(0);
    let version_width = paths
        .iter()
        .map(|path| path.version_text().len())
        .max()
        .unwrap_or(0);

    for path in paths {
        print!(
            "{:<name_width$}  {}",
            path.name,
            colored_version(path.version_text())
        );

        if show_path {
            let padding = version_width.saturating_sub(path.version_text().len());
            print!("{}  {}", " ".repeat(padding), path.path);
        }

        println!();
    }
}

fn colored_version(version: &str) -> String {
    let style = Style::new().fg_color(Some(AnsiColor::Magenta.into()));
    format!("{style}{version}{style:#}")
}

fn split_hash(basename: &str) -> (&str, &str) {
    if basename.len() > 33 && basename.as_bytes().get(32) == Some(&b'-') {
        (&basename[..32], &basename[33..])
    } else {
        ("", basename)
    }
}

fn split_name_version(package: &str) -> (&str, Option<&str>) {
    for (index, _) in package.match_indices('-') {
        if package
            .as_bytes()
            .get(index + 1)
            .is_some_and(u8::is_ascii_digit)
        {
            return (&package[..index], Some(&package[index + 1..]));
        }
    }

    (package, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_plain_package_version() {
        let (hash, package) = split_hash("zmfk26vyyl0z8r8c8fpf9xnf44kmg7jp-libadwaita-1.9.1");
        let (name, version) = split_name_version(package);

        assert_eq!(hash, "zmfk26vyyl0z8r8c8fpf9xnf44kmg7jp");
        assert_eq!(name, "libadwaita");
        assert_eq!(version, Some("1.9.1"));
    }

    #[test]
    fn parses_names_with_numbers_before_version() {
        let (_, package) =
            split_hash("03i15b6ij9b2yhisgkgyji53nqk9h8xw-python3.13-service-identity-24.2.0");
        let (name, version) = split_name_version(package);

        assert_eq!(name, "python3.13-service-identity");
        assert_eq!(version, Some("24.2.0"));
    }

    #[test]
    fn computes_transitive_reverse_references() {
        let path_info = NixPathInfo {
            store_dir: "/nix/store".to_owned(),
            info: BTreeMap::from([
                (
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target-1.0".to_owned(),
                    StorePathInfo {
                        references: vec![],
                        nar_size: None,
                    },
                ),
                (
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-middle-1.0".to_owned(),
                    StorePathInfo {
                        references: vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target-1.0".to_owned()],
                        nar_size: None,
                    },
                ),
                (
                    "cccccccccccccccccccccccccccccccc-top-1.0".to_owned(),
                    StorePathInfo {
                        references: vec!["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-middle-1.0".to_owned()],
                        nar_size: None,
                    },
                ),
            ]),
        };

        let graph = StoreGraph::from_path_info(path_info);
        let roots = BTreeSet::from(["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target-1.0".to_owned()]);

        assert_eq!(
            graph.transitive_required_by(&roots),
            BTreeSet::from([
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-middle-1.0".to_owned(),
                "cccccccccccccccccccccccccccccccc-top-1.0".to_owned(),
            ])
        );
    }

    #[test]
    fn default_search_matches_substrings() {
        let graph = search_test_graph();
        let matches = graph.search(&SearchMode::Contains("gtk4".to_owned()));

        assert_eq!(path_names(matches), vec!["gtk4", "gtk4-layer-shell"]);
    }

    #[test]
    fn whole_search_matches_only_complete_fields() {
        let graph = search_test_graph();
        let matches = graph.search(&SearchMode::Whole("gtk4".to_owned()));

        assert_eq!(path_names(matches), vec!["gtk4"]);
    }

    #[test]
    fn regex_search_matches_paths() -> Result<()> {
        let graph = search_test_graph();
        let cli = test_cli("^gtk4(-layer)?-shell$");
        let matches = graph.search(&SearchMode::new(&Cli { regex: true, ..cli })?);

        assert_eq!(path_names(matches), vec!["gtk4-layer-shell"]);
        Ok(())
    }

    #[test]
    fn reports_invalid_regex() {
        let cli = Cli {
            regex: true,
            ..test_cli("[")
        };

        let error = SearchMode::new(&cli).expect_err("invalid regex should fail");

        assert!(error.to_string().contains("invalid regex '['"));
    }

    #[test]
    fn reads_cached_path_info_for_matching_current_system() -> Result<()> {
        let cache_dir = test_cache_dir("matching-current-system");
        let current_system = Path::new("/nix/store/system-a");
        let path_info = test_path_info();

        write_cached_path_info(&cache_dir, current_system, &path_info)?;
        let cached = read_cached_path_info(&cache_dir, current_system)?;

        assert_eq!(cached, Some(path_info));
        let _ = fs::remove_dir_all(cache_dir);
        Ok(())
    }

    #[test]
    fn ignores_cached_path_info_for_stale_current_system() -> Result<()> {
        let cache_dir = test_cache_dir("stale-current-system");

        write_cached_path_info(
            &cache_dir,
            Path::new("/nix/store/system-a"),
            &test_path_info(),
        )?;
        let cached = read_cached_path_info(&cache_dir, Path::new("/nix/store/system-b"))?;

        assert_eq!(cached, None);
        let _ = fs::remove_dir_all(cache_dir);
        Ok(())
    }

    #[test]
    fn ignores_corrupt_cached_path_info() -> Result<()> {
        let cache_dir = test_cache_dir("corrupt-cache");
        fs::create_dir_all(&cache_dir)?;
        fs::write(cache_path(&cache_dir), "{")?;

        let cached = read_cached_path_info(&cache_dir, Path::new("/nix/store/system-a"))?;

        assert_eq!(cached, None);
        let _ = fs::remove_dir_all(cache_dir);
        Ok(())
    }

    fn test_path_info() -> NixPathInfo {
        NixPathInfo {
            store_dir: "/nix/store".to_owned(),
            info: BTreeMap::from([(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target-1.0".to_owned(),
                StorePathInfo {
                    references: vec![],
                    nar_size: Some(1),
                },
            )]),
        }
    }

    fn search_test_graph() -> StoreGraph {
        StoreGraph::from_path_info(NixPathInfo {
            store_dir: "/nix/store".to_owned(),
            info: BTreeMap::from([
                (
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-gtk4-4.22.4".to_owned(),
                    StorePathInfo {
                        references: vec![],
                        nar_size: None,
                    },
                ),
                (
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-gtk4-layer-shell-1.1.0".to_owned(),
                    StorePathInfo {
                        references: vec![],
                        nar_size: None,
                    },
                ),
            ]),
        })
    }

    fn path_names(paths: Vec<&StorePath>) -> Vec<&str> {
        paths.into_iter().map(|path| path.name.as_str()).collect()
    }

    fn test_cli(query: &str) -> Cli {
        Cli {
            query: query.to_owned(),
            requires: false,
            required_by: false,
            direct: false,
            path: false,
            whole: false,
            regex: false,
        }
    }

    fn test_cache_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before Unix epoch")
            .as_nanos();
        env::temp_dir().join(format!(
            "nix-installed-{name}-{}-{nanos}",
            std::process::id()
        ))
    }
}
