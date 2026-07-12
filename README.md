# nix-installed

> [!NOTE]
> Mostly vibe-coded with Codex

Search packages in the closure of the current NixOS system.

`nix-installed` reads `nix path-info -r --json --json-format 2 /run/current-system`,
parses package names and versions from Nix store paths, and prints compact,
aligned results.

## Usage

```sh
nix-installed QUERY
```

Examples:

```sh
nix-installed gtk4
nix-installed gtk4 --whole
nix-installed '^gtk4$' --regex
nix-installed libadwaita --path
nix-installed libadwaita --requires --direct
nix-installed glib --required-by
```

Options:

- `-p, --path`: include full store paths.
- `-w, --whole`: match only a complete package name, version, basename, or store path.
- `--regex`: treat the query as a case-insensitive regular expression.
- `--requires`: show packages required by the match.
- `--required-by`: show installed packages that require the match.
- `--direct`: limit relationship output to direct graph edges.

`--whole` and `--regex` are mutually exclusive.

## Cache

The current system closure is cached under the user cache directory:

- `$XDG_CACHE_HOME/nix-installed/current-system-path-info.json`
- `~/.cache/nix-installed/current-system-path-info.json` when `XDG_CACHE_HOME` is unset

The cache is keyed by the `/run/current-system` symlink target. When the current
system changes, the cache is ignored and regenerated. Old system caches are not
kept.

## Development

```sh
cargo fmt --check
cargo test
cargo build
```

With Nix:

```sh
nix build
```
