use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Command;

use anstyle::{AnsiColor, Style};
use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgGroup, Parser};
use serde::Deserialize;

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
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NixPathInfo {
    store_dir: String,
    info: BTreeMap<String, StorePathInfo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StorePathInfo {
    references: Vec<String>,
    #[allow(dead_code)]
    nar_size: Option<u64>,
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
        .to_lowercase()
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

    fn search(&self, query: &str) -> Vec<&StorePath> {
        let query = query.to_lowercase();
        self.sorted_paths()
            .filter(|path| path.searchable_text().contains(&query))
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
    let graph = load_current_system_graph()?;
    let matches = graph.search(&cli.query);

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

fn load_current_system_graph() -> Result<StoreGraph> {
    let output = Command::new("nix")
        .args([
            "path-info",
            "-r",
            "--json",
            "--json-format",
            "2",
            "/run/current-system",
        ])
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

    Ok(StoreGraph::from_path_info(path_info))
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
}
