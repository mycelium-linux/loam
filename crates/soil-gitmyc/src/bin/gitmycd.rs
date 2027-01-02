//! `gitmycd` — serve the capability forge, mint capabilities, and mount a commit
//! into a VFS as content.
//!
//! ```text
//! gitmycd keygen --key ~/.config/gitmyc/key
//! gitmycd mint --repo fpl/edgerunner --sub agent:sess_x --read 'refs/heads/*' --ttl 600
//! gitmycd verify --repo fpl/edgerunner <token>
//! gitmycd serve --addr 127.0.0.1:18200 --upstream-token-file ~/gitmyc/upstream-token
//! gitmycd mount --vfs ~/.local/share/soil/vfs --repo fpl/edgerunner --ref main
//! ```

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use ed25519_dalek::SigningKey;
use fungos_vfs::Hydrator as _;
use soil_gitmyc::{
    Claims, Forge, capability, local::LocalRepo, project::is_repo, serve::ForgeState,
};

#[derive(Parser, Debug)]
#[command(name = "gitmycd", about = "git.myc capability forge")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Create an ed25519 signing key (32 bytes, hex, mode 0600).
    Keygen {
        #[arg(long, default_value = "~/.config/gitmyc/key")]
        key: String,
    },
    /// Print the public key of a signing key.
    Pubkey {
        #[arg(long, default_value = "~/.config/gitmyc/key")]
        key: String,
    },
    /// Mint a capability.
    Mint {
        #[arg(long, default_value = "~/.config/gitmyc/key")]
        key: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        sub: String,
        /// Ref pattern (repeatable). Defaults to `*`.
        #[arg(long = "read")]
        read: Vec<String>,
        /// Writable ref pattern (repeatable). Any write makes it a write capability.
        #[arg(long = "write")]
        write: Vec<String>,
        /// Pin to a commit: the capability then resolves no refs at all.
        #[arg(long)]
        commit: Option<String>,
        #[arg(long, default_value_t = 600)]
        ttl: i64,
    },
    /// Verify a capability against a repository, as a server would.
    Verify {
        #[arg(long, default_value = "~/.config/gitmyc/key")]
        key: String,
        #[arg(long)]
        repo: String,
        token: String,
    },
    /// Serve capabilities, git smart-HTTP and the tree/blob projection.
    Serve {
        #[arg(long, default_value = "127.0.0.1:18200")]
        addr: String,
        #[arg(long, default_value = "https://git.fpl.dev")]
        upstream: String,
        #[arg(long, default_value = "https://git.fpl.dev/api/v1")]
        api: String,
        #[arg(long, env = "GITMYC_UPSTREAM_USER", default_value = "")]
        upstream_user: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN", default_value = "")]
        upstream_token: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN_FILE")]
        upstream_token_file: Option<PathBuf>,
        #[arg(long, default_value = "~/.config/gitmyc/key")]
        key: String,
        /// The refs authority's file. Refs are ours because the forge can only
        /// serve them, not move them.
        #[arg(long, default_value = "~/.local/share/gitmyc/refs.sqlite3")]
        refs: PathBuf,
        /// Pull requests and their verdicts.
        #[arg(long, default_value = "~/.local/share/gitmyc/pulls.sqlite3")]
        pulls: PathBuf,
        /// Admin token for `POST /mint`. Unset disables minting on this node.
        #[arg(long, env = "GITMYC_ADMIN_TOKEN")]
        admin_token: Option<String>,
    },
    /// Answer git's credential prompt with a capability.
    ///
    /// git calls an askpass helper twice — once for the username, once for the
    /// password — with a prompt string as the only argument. The capability is
    /// the password; the username is decoration. This is how a host program (a
    /// shell, a build) authenticates without the caller holding any durable
    /// credential: the capability is already in a file with a short TTL.
    Askpass {
        /// File holding the capability. `GIT_MYC_CAP_FILE` when omitted.
        #[arg(long, env = "GIT_MYC_CAP_FILE")]
        cap_file: Option<PathBuf>,
        /// git's prompt ("Username for ..." or "Password for ...").
        #[arg(default_value = "")]
        prompt: String,
    },
    /// Write a manifest: every path in a commit with its content id and size.
    ///
    /// This is the one node that pays for the bytes. Every other node reads the
    /// manifest and hydrates what it actually opens.
    Manifest {
        #[arg(long)]
        repo: String,
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
        /// Where to write it. `-` prints it.
        #[arg(long, default_value = "-")]
        out: String,
        #[arg(long, default_value = "https://git.fpl.dev")]
        upstream: String,
        #[arg(long, default_value = "https://git.fpl.dev/api/v1")]
        api: String,
        #[arg(long, env = "GITMYC_UPSTREAM_USER", default_value = "")]
        upstream_user: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN", default_value = "")]
        upstream_token: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN_FILE")]
        upstream_token_file: Option<PathBuf>,
    },
    /// Search a manifest without fetching it: ask the shipped index which
    /// documents contain every trigram of the pattern, and hydrate nothing.
    ///
    /// The index is corpus-level and keyed by content id (`fungos-content`), so it
    /// is deduplicated, cannot go stale (changed bytes are a different id), and
    /// ships with the content it describes. A per-file Bloom filter was measured
    /// and deleted - it kept two thirds of a corpus as candidates; see
    /// `src/search.rs`.
    Find {
        /// A manifest with a shipped index: answers from paths and content ids alone.
        #[arg(long, conflicts_with = "vfs")]
        manifest: Option<PathBuf>,
        /// Or a VFS root holding a mounted subtree (scans; placeholders cost a fetch).
        #[arg(long)]
        vfs: Option<String>,
        /// Namespace prefix to search under, for `--vfs`.
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long)]
        pattern: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// With `--manifest`: hydrate the hits to print snippets (one fetch each).
        #[arg(long)]
        snippets: bool,
        #[arg(long, default_value = "https://git.fpl.dev/api/v1")]
        api: String,
        #[arg(long, env = "GITMYC_UPSTREAM_USER", default_value = "")]
        upstream_user: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN", default_value = "")]
        upstream_token: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN_FILE")]
        upstream_token_file: Option<PathBuf>,
    },
    /// Register a manifest into a VFS without fetching a byte, then optionally
    /// hydrate one path to prove the pull-through works.
    Hydrate {
        #[arg(long)]
        vfs: String,
        #[arg(long)]
        manifest: PathBuf,
        /// Pull this repository-relative path now (repeatable).
        #[arg(long = "path")]
        paths: Vec<String>,
        #[arg(long, default_value = "https://git.fpl.dev/api/v1")]
        api: String,
        #[arg(long, env = "GITMYC_UPSTREAM_USER", default_value = "")]
        upstream_user: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN", default_value = "")]
        upstream_token: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN_FILE")]
        upstream_token_file: Option<PathBuf>,
    },
    /// Make the forges agree with the authority.
    ///
    /// A landing moves a ref here; this puts that answer back on the forge, so a
    /// mirror is only ever one run behind and drift is a number, not a suspicion.
    Replicate {
        #[arg(long)]
        repo: String,
        /// `name=url`, repeatable. Credentials come from the token flags.
        #[arg(long = "target")]
        targets: Vec<String>,
        /// Token for targets whose URL host matches this prefix (repeatable:
        /// `https://git.fpl.dev=@file`).
        #[arg(long = "token-for", value_name = "PREFIX=FILE")]
        token_for: Vec<String>,
        /// Where the token-free flag form points: one token file for all targets.
        #[arg(long, env = "GITMYC_MIRROR_TOKEN_FILE")]
        token_file: Option<PathBuf>,
        #[arg(long, default_value = "~/.cache/gitmyc/mirror")]
        cache: String,
        #[arg(long, default_value = "~/.local/share/gitmyc/refs.sqlite3")]
        refs: PathBuf,
        /// Report what would move without moving it.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, env = "GITMYC_UPSTREAM_USER", default_value = "gitmyc")]
        mirror_user: String,
    },
    /// Materialize a commit into a VFS namespace, as content.
    Mount {
        /// VFS root, or a name under `$XDG_DATA_HOME/soil/vfs`.
        #[arg(long, default_value = "git-myc")]
        vfs: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN", default_value = "")]
        upstream_token: String,
        #[arg(long, env = "GITMYC_UPSTREAM_TOKEN_FILE")]
        upstream_token_file: Option<PathBuf>,
        #[arg(long, default_value = "https://git.fpl.dev")]
        upstream: String,
        #[arg(long, default_value = "https://git.fpl.dev/api/v1")]
        api: String,
        #[arg(long, env = "GITMYC_UPSTREAM_USER", default_value = "")]
        upstream_user: String,
        #[arg(long)]
        repo: String,
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
        /// Print what would be written without writing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Materialize a local git checkout into a VFS namespace.
    MountLocal {
        #[arg(long, default_value = "git-myc")]
        vfs: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long = "ref", default_value = "HEAD")]
        ref_name: String,
        /// Mount the working tree, including uncommitted files.
        #[arg(long)]
        working_tree: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show local checkout status.
    Status {
        #[arg(long)]
        repo: PathBuf,
    },
    /// Show local checkout diff against HEAD.
    Diff {
        #[arg(long)]
        repo: PathBuf,
    },
    /// Diff a VFS prefix against a git commit, without touching the worktree.
    DiffVfs {
        #[arg(long)]
        vfs: String,
        #[arg(long)]
        prefix: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "HEAD")]
        base: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Reset a local checkout, with optional expected-HEAD CAS.
    Reset {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "HEAD")]
        to: String,
        #[arg(long)]
        expected: Option<String>,
        /// Discard worktree and index changes.
        #[arg(long)]
        hard: bool,
    },
    /// Apply a patch to a local checkout, commit it, and check expected HEAD.
    Apply {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        patch: PathBuf,
        #[arg(long)]
        expected: Option<String>,
        #[arg(long, default_value = "theseus: apply VFS edits")]
        message: String,
        #[arg(long)]
        dry_run: bool,
        /// Apply and stage, but do not commit.
        #[arg(long)]
        no_commit: bool,
    },
    /// Commit already-staged local changes after a CAS check.
    Commit {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        expected: Option<String>,
        #[arg(long, default_value = "theseus: apply VFS edits")]
        message: String,
    },
    /// Capture a worktree's dirty state into a keyed VFS overlay.
    OverlayCapture {
        #[arg(long, default_value_t = String::from("git-myc"))]
        vfs: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        name: String,
        #[arg(long, default_value = soil_gitmyc::overlay::DEFAULT_PREFIX)]
        prefix: String,
        #[arg(long, default_value = "gitmycd")]
        owner: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        session: Option<String>,
    },
    /// Watch a worktree and capture edits with bounded debounce.
    OverlayWatch {
        #[arg(long, default_value_t = String::from("git-myc"))]
        vfs: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        name: String,
        #[arg(long, default_value = soil_gitmyc::overlay::DEFAULT_PREFIX)]
        prefix: String,
        #[arg(long, default_value = "gitmycd")]
        owner: String,
        #[arg(long, default_value_t = 100)]
        debounce_ms: u64,
        #[arg(long, default_value_t = 800)]
        max_wait_ms: u64,
    },
    /// Resume a captured overlay onto a fresh placement.
    OverlayResume {
        #[arg(long, default_value_t = String::from("git-myc"))]
        vfs: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        name: String,
        #[arg(long)]
        path: PathBuf,
        #[arg(long, default_value = soil_gitmyc::overlay::DEFAULT_PREFIX)]
        prefix: String,
    },
    /// Fold an overlay into a commit, clear it, and push canonical + mirror.
    OverlayFold {
        #[arg(long, default_value_t = String::from("git-myc"))]
        vfs: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        name: String,
        #[arg(long, default_value = "gitmyc: fold worktree overlay")]
        message: String,
        /// Remote name or URL to push non-force; repeats for canonical + mirror.
        #[arg(long = "push")]
        push: Vec<String>,
        /// Existing gitmyc refs authority (sqlite) for a CAS-fenced ref update.
        #[arg(long)]
        refs: Option<PathBuf>,
    },
    /// Show the latest keyed overlay and whether its base has moved.
    OverlayStatus {
        #[arg(long, default_value_t = String::from("git-myc"))]
        vfs: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        name: String,
    },
    /// Join exact accepted predecessor commits into an isolated integration checkout.
    ///
    /// The checkout must be clean. The target HEAD is CAS-checked before any
    /// merge; a conflict aborts the join and is reported with the conflicted paths.
    Join {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        expected: Option<String>,
        #[arg(long, default_value = "gitmyc: join accepted predecessor commits")]
        message: String,
        #[arg(required = true)]
        commits: Vec<String>,
    },
    /// List open GitHub PRs for a head branch via the FPL-auth Geode bridge.
    ForgePrList {
        /// Desktop-scoped forge config (JSON, references only, no secrets).
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "fpl")]
        desktop: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "github")]
        endpoint: String,
        #[arg(long)]
        head: String,
        #[arg(long, default_value = "~/.geode/geode.sock")]
        geode_socket: String,
    },
    /// Create a GitHub PR via the FPL-auth Geode bridge (duplicate-guarded).
    ForgePrCreate {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "fpl")]
        desktop: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "github")]
        endpoint: String,
        #[arg(long)]
        head: String,
        #[arg(long)]
        base: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        body_file: PathBuf,
        #[arg(long, default_value = "~/.geode/geode.sock")]
        geode_socket: String,
    },
    /// Merge an existing GitHub PR via the FPL-auth Geode bridge
    /// (forge.pr.merge). The only verb that may land on a protected
    /// base; PR must be open, expected tips verified when given,
    /// already-merged returns state. Head branch is never deleted.
    ForgePrMerge {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "fpl")]
        desktop: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "github")]
        endpoint: String,
        #[arg(long)]
        pr: u64,
        /// rebase (default, ff-preserving) | merge | squash
        #[arg(long, default_value = "rebase")]
        method: String,
        #[arg(long)]
        expected_head: Option<String>,
        #[arg(long)]
        expected_base: Option<String>,
        #[arg(long, default_value = "~/.geode/geode.sock")]
        geode_socket: String,
    },
    /// Trigger the downstream pull-mirror sync for a repo just pushed
    /// (sync-on-forge-push): policy-authorizes, leases nothing, runs the
    /// configured `mirror_sync` hook. Kills the mirror interval lag.
    ForgeMirrorSync {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "fpl")]
        desktop: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "github")]
        endpoint: String,
        #[arg(long, default_value = "~/.geode/geode.sock")]
        geode_socket: String,
    },
    /// Create a GitHub repo via the FPL-auth Geode bridge (private by
    /// default, duplicate-guarded, allowlist-scoped).
    ForgeRepoCreate {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "fpl")]
        desktop: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "github")]
        endpoint: String,
        #[arg(long)]
        description: Option<String>,
        /// Create public instead of private (explicit opt-in).
        #[arg(long)]
        public: bool,
        #[arg(long, default_value = "~/.geode/geode.sock")]
        geode_socket: String,
    },
    /// Fetch from the forge into a local checkout via a git.fetch lease.
    ForgeFetch {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "fpl")]
        desktop: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "github")]
        endpoint: String,
        #[arg(long)]
        local: PathBuf,
        #[arg(long, default_value = "~/.geode/geode.sock")]
        geode_socket: String,
        refspecs: Vec<String>,
    },
    /// Push one branch via a git.push lease. Main/master only as the
    /// initial push into an empty repo; never force.
    ForgePush {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "fpl")]
        desktop: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "github")]
        endpoint: String,
        #[arg(long)]
        local: PathBuf,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long, default_value = "~/.geode/geode.sock")]
        geode_socket: String,
    },
    /// Internal: git credential helper reading the lease from fd 3.
    #[command(hide = true)]
    ForgeCredHelper { action: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Args::parse().command {
        Command::Keygen { key } => keygen(&key),
        Command::Pubkey { key } => {
            println!(
                "{}",
                capability::hex(load_key(&key)?.verifying_key().as_bytes())
            );
            Ok(())
        }
        Command::Mint {
            key,
            repo,
            sub,
            read,
            write,
            commit,
            ttl,
        } => {
            let signing = load_key(&key)?;
            let now = capability::now_secs();
            let ceiling = if write.is_empty() {
                capability::MAX_READ_TTL_SECS
            } else {
                capability::MAX_WRITE_TTL_SECS
            };
            let claims = Claims {
                v: 1,
                repo,
                commit,
                read: if read.is_empty() {
                    vec!["*".to_string()]
                } else {
                    read
                },
                write,
                sub,
                iat: now,
                exp: now + ttl.clamp(1, ceiling),
                nonce: capability::nonce(),
                kind: "read".to_string(),
            };
            println!("{}", claims.mint(&signing));
            Ok(())
        }
        Command::Verify { key, repo, token } => {
            let signing = load_key(&key)?;
            let claims = Claims::verify(
                &token,
                &signing.verifying_key(),
                capability::now_secs(),
                &repo,
            )?;
            println!(
                "ok sub={} repo={} exp={} nonce={}",
                claims.sub, claims.repo, claims.exp, claims.nonce
            );
            Ok(())
        }
        Command::Serve {
            addr,
            upstream,
            api,
            upstream_user,
            upstream_token,
            upstream_token_file,
            key,
            refs,
            pulls,
            admin_token,
        } => {
            let token = read_upstream_token(upstream_token, upstream_token_file)?;
            let state = ForgeState {
                key: load_key(&key)?,
                forge: Forge::new(upstream, api, upstream_user, token),
                refs: std::sync::Arc::new(tokio::sync::Mutex::new(soil_gitmyc::Refs::open(
                    expand_path(&refs),
                )?)),
                pulls: std::sync::Arc::new(tokio::sync::Mutex::new(
                    soil_gitmyc::pulls::Pulls::open(expand_path(&pulls))?,
                )),
                admin_token,
            };
            let listener = tokio::net::TcpListener::bind(&addr)
                .await
                .with_context(|| format!("bind {addr}"))?;
            println!("gitmycd listening on http://{addr}");
            axum::serve(listener, soil_gitmyc::serve::router(state)).await?;
            Ok(())
        }
        Command::Askpass { cap_file, prompt } => {
            let path: Option<PathBuf> = cap_file.as_ref().map(|path| expand_path(path));
            println!(
                "{}",
                soil_gitmyc::askpass::answer(path.as_deref(), &prompt)?
            );
            Ok(())
        }
        Command::Manifest {
            repo,
            ref_name,
            out,
            upstream,
            api,
            upstream_user,
            upstream_token,
            upstream_token_file,
        } => {
            if !is_repo(&repo) {
                bail!("repo must be owner/name");
            }
            let token = read_upstream_token(upstream_token, upstream_token_file)?;
            let forge = Forge::new(upstream, api, upstream_user, token);
            let resolved = forge.resolve(&repo, &ref_name).await?;
            let manifest =
                soil_gitmyc::Manifest::build(&forge, &repo, &resolved.commit, &resolved.prefix())
                    .await?;
            if out == "-" {
                println!("{}", serde_json::to_string_pretty(&manifest)?);
            } else {
                manifest.write(&expand(&out))?;
                println!(
                    "{} entries for {}@{} -> {}",
                    manifest.entries.len(),
                    manifest.repo,
                    &resolved.commit[..8.min(resolved.commit.len())],
                    out
                );
            }
            Ok(())
        }
        Command::Find {
            manifest,
            vfs,
            prefix,
            pattern,
            limit,
            snippets,
            api,
            upstream_user,
            upstream_token,
            upstream_token_file,
        } => {
            if let Some(manifest) = manifest {
                let manifest = soil_gitmyc::Manifest::read(&expand_path(&manifest))?;
                let hits = manifest.search(&pattern);
                println!(
                    "{} documents match {:?} (index, 0 bytes fetched, {} indexed)",
                    hits.len(),
                    pattern,
                    manifest.entries.len()
                );
                let hydrator = snippets.then(|| {
                    let token =
                        read_upstream_token(upstream_token.clone(), upstream_token_file.clone());
                    token.map(|token| {
                        soil_gitmyc::ForgeHydrator::new(
                            api.clone(),
                            upstream_user.clone(),
                            token,
                            manifest.repo.clone(),
                            manifest.commit.clone(),
                            manifest.prefix.clone(),
                        )
                    })
                });
                let hydrator = hydrator.transpose()?;
                for (path, content_id) in hits.iter().take(limit) {
                    match &hydrator {
                        None => println!("{path}  {content_id}"),
                        Some(hydrator) => {
                            let id = fungos_vfs::ContentId::parse(content_id)
                                .map_err(|_| anyhow::anyhow!("bad content id {content_id}"))?;
                            let full = format!("{}/{}", manifest.prefix, path);
                            match hydrator.fetch(&full, &id, 0) {
                                Ok(bytes) => {
                                    match soil_gitmyc::scan(path, &bytes, &pattern, 1).first() {
                                        Some(hit) => {
                                            println!("{path}:{}: {}", hit.line, hit.text.trim())
                                        }
                                        None => println!("{path}  (candidate, no literal match)"),
                                    }
                                }
                                Err(failure) => println!("{path}  (hydrate failed: {failure})"),
                            }
                        }
                    }
                }
                return Ok(());
            }
            let (Some(vfs), Some(prefix)) = (vfs, prefix) else {
                bail!("find needs --manifest, or --vfs with --prefix");
            };
            let root = vfs_root(&vfs);
            let mut store = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Cache)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let entries = store.list(&prefix)?;
            let (mut scanned, mut cold, mut hits) = (0, 0, 0);
            for entry in entries {
                if hits >= limit {
                    break;
                }
                if !soil_gitmyc::search::is_searchable(&entry.media_type) {
                    continue;
                }
                match store.get(&entry.path) {
                    Ok(bytes) => {
                        scanned += 1;
                        for hit in soil_gitmyc::scan(&entry.path, &bytes, &pattern, limit - hits) {
                            println!("{}:{}: {}", hit.path, hit.line, hit.text.trim());
                            hits += 1;
                        }
                    }
                    Err(fungos_vfs::VfsError::NotHydrated(_)) => cold += 1,
                    Err(failure) => eprintln!("{}: {failure}", entry.path),
                }
            }
            println!("--- {hits} hits, {scanned} files scanned, {cold} placeholders skipped");
            Ok(())
        }
        Command::Hydrate {
            vfs,
            manifest,
            paths,
            api,
            upstream_user,
            upstream_token,
            upstream_token_file,
        } => {
            let manifest = soil_gitmyc::Manifest::read(&expand_path(&manifest))?;
            let root = vfs_root(&vfs);
            let mut store = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Cache)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let registered = manifest.register(&mut store)?;
            println!(
                "registered {registered} placeholders under {} (fetched 0 bytes)",
                manifest.prefix
            );
            if paths.is_empty() {
                let (present, total) = manifest.coverage(&store)?;
                println!("coverage {present}/{total}");
                return Ok(());
            }
            let token = read_upstream_token(upstream_token, upstream_token_file)?;
            let hydrator = soil_gitmyc::ForgeHydrator::new(
                api,
                upstream_user,
                token,
                manifest.repo.clone(),
                manifest.commit.clone(),
                manifest.prefix.clone(),
            );
            for path in paths {
                let full = format!("{}/{}", manifest.prefix, path);
                let bytes = store
                    .get_or_hydrate(&full, &hydrator)
                    .with_context(|| format!("hydrate {full}"))?;
                println!(
                    "  {path}: {} bytes, {}",
                    bytes.len(),
                    fungos_vfs::ContentId::from_bytes(&bytes)
                );
            }
            let (present, total) = manifest.coverage(&store)?;
            println!("coverage {present}/{total}");
            Ok(())
        }
        Command::Replicate {
            repo,
            targets,
            token_for,
            token_file,
            cache,
            refs,
            dry_run,
            mirror_user,
        } => {
            if !is_repo(&repo) {
                bail!("repo must be owner/name");
            }
            if targets.is_empty() {
                bail!("at least one --target name=url is required");
            }
            let mut parsed = Vec::new();
            for spec in &targets {
                let (name, url) = spec
                    .split_once('=')
                    .with_context(|| format!("--target {spec:?} is not name=url"))?;
                // A bare host means "this repo on that forge": the common case is
                // `gitea=https://git.fpl.dev`, not a URL repeated per repo.
                let url = if url
                    .trim_end_matches('/')
                    .split("://")
                    .nth(1)
                    .is_some_and(|rest| !rest.contains('/'))
                {
                    format!("{}/{repo}.git", url.trim_end_matches('/'))
                } else {
                    url.to_string()
                };
                let url = url.as_str();
                // The token for a target comes from the prefix that matches its URL,
                // else from the single token file. Read once, kept in memory for the
                // run, never written anywhere.
                let matched = token_for
                    .iter()
                    .filter_map(|pair| pair.split_once('='))
                    .find(|(prefix, _)| url.starts_with(*prefix))
                    .map(|(_, file)| file.to_string());
                let source =
                    matched.or_else(|| token_file.as_ref().map(|file| file.display().to_string()));
                let token = match source {
                    Some(file) => {
                        let text = std::fs::read_to_string(expand(&file))
                            .with_context(|| format!("read mirror token {file}"))?;
                        Some(text.trim().to_string())
                    }
                    None => None,
                };
                parsed.push(soil_gitmyc::Target {
                    name: name.to_string(),
                    url: url.to_string(),
                    token,
                });
            }
            let store = soil_gitmyc::Refs::open(expand_path(&refs))?;
            let held = store.list(&repo)?;
            if held.is_empty() {
                println!("no refs held for {repo}");
                return Ok(());
            }
            let cache_path = expand(&cache);
            let askpass = soil_gitmyc::replicate::write_askpass(&cache_path, &mirror_user)?;
            let report = soil_gitmyc::replicate::replicate(
                &repo,
                &held,
                &cache_path,
                &parsed,
                &askpass,
                dry_run,
            )?;
            for row in &report.rows {
                let targets: Vec<String> = row
                    .targets
                    .iter()
                    .map(|(name, sha)| {
                        format!(
                            "{name}={}",
                            sha.as_deref()
                                .map(|s| &s[..8.min(s.len())])
                                .unwrap_or("absent")
                        )
                    })
                    .collect();
                println!(
                    "  {:<34} authority={} {} {}",
                    row.reference,
                    &row.authority[..8.min(row.authority.len())],
                    targets.join(" "),
                    row.action
                );
                if let Some(detail) = &row.detail {
                    println!("     {detail}");
                }
            }
            println!(
                "{} refs, {} needing attention",
                report.rows.len(),
                report.drifted()
            );
            Ok(())
        }
        Command::Mount {
            vfs,
            upstream_token,
            upstream_token_file,
            upstream,
            api,
            upstream_user,
            repo,
            ref_name,
            dry_run,
        } => {
            if !is_repo(&repo) {
                bail!("repo must be owner/name");
            }
            let token = read_upstream_token(upstream_token, upstream_token_file)?;
            let forge = Forge::new(upstream, api, upstream_user, token);
            let resolved = forge.resolve(&repo, &ref_name).await?;
            println!(
                "{} {} -> {}",
                resolved.repo, resolved.requested, resolved.commit
            );
            if dry_run {
                for entry in forge.tree(&repo, &resolved.commit).await? {
                    println!("  {} ({} bytes)", entry.path, entry.size);
                }
                return Ok(());
            }
            let root = vfs_root(&vfs);
            let mut vfs = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Cache)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let entries = forge
                .materialize(&mut vfs, &resolved.prefix(), &resolved)
                .await?;
            println!(
                "mounted {} files under {} (vfs {})",
                entries.len(),
                resolved.prefix(),
                root.display()
            );
            Ok(())
        }
        Command::MountLocal {
            vfs,
            repo,
            ref_name,
            working_tree,
            dry_run,
        } => {
            let local = LocalRepo::open(&repo)?;
            let prefix = if working_tree {
                "local@working".to_string()
            } else {
                let commit = local.resolve(&ref_name)?;
                format!("local@{}", &commit[..12.min(commit.len())])
            };
            if dry_run {
                if working_tree {
                    println!("{} files from working tree", local.working_tree()?.len());
                } else {
                    let commit = local.resolve(&ref_name)?;
                    println!("{} files from {commit}", local.tree(&commit)?.len());
                }
                return Ok(());
            }
            let root = vfs_root(&vfs);
            let mut vfs_handle = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Full)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let count = if working_tree {
                local.mount_working_tree(&mut vfs_handle, &prefix)?
            } else {
                let commit = local.resolve(&ref_name)?;
                local.mount_commit(&mut vfs_handle, &prefix, &commit)?
            };
            println!(
                "mounted {count} files under {prefix} (vfs {})",
                root.display()
            );
            Ok(())
        }
        Command::Status { repo } => {
            let local = LocalRepo::open(&repo)?;
            print!("{}", local.status()?);
            Ok(())
        }
        Command::Diff { repo } => {
            let local = LocalRepo::open(&repo)?;
            print!("{}", local.diff()?);
            Ok(())
        }
        Command::DiffVfs {
            vfs,
            prefix,
            repo,
            base,
            out,
        } => {
            let local = LocalRepo::open(&repo)?;
            let root = vfs_root(&vfs);
            let vfs_handle = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Full)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let patch = local.diff_vfs(&vfs_handle, &prefix, &base)?;
            if let Some(path) = out {
                std::fs::write(&path, patch)?;
                println!("{}", path.display());
            } else {
                print!("{patch}");
            }
            Ok(())
        }
        Command::Reset {
            repo,
            to,
            expected,
            hard,
        } => {
            let local = LocalRepo::open(&repo)?;
            println!("{}", local.reset(&to, expected.as_deref(), hard)?);
            Ok(())
        }
        Command::Apply {
            repo,
            patch,
            expected,
            message,
            dry_run,
            no_commit,
        } => {
            let local = LocalRepo::open(&repo)?;
            if dry_run {
                println!("{}", local.head()?);
            } else if no_commit {
                println!("{}", local.apply_staged(&patch, expected.as_deref())?);
            } else {
                println!(
                    "{}",
                    local.apply(&patch, expected.as_deref(), &message, false)?
                );
            }
            Ok(())
        }
        Command::Commit {
            repo,
            expected,
            message,
        } => {
            let local = LocalRepo::open(&repo)?;
            println!("{}", local.commit(expected.as_deref(), &message)?);
            Ok(())
        }
        Command::OverlayCapture {
            vfs,
            repo,
            name,
            prefix,
            owner,
            task,
            session,
        } => {
            let root = vfs_root(&vfs);
            let mut store = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Full)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let report = soil_gitmyc::overlay::capture(
                &mut store,
                &repo,
                &name,
                &prefix,
                &owner,
                task.as_deref(),
                session.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Command::OverlayWatch {
            vfs,
            repo,
            name,
            prefix,
            owner,
            debounce_ms,
            max_wait_ms,
        } => {
            let root = vfs_root(&vfs);
            let mut store = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Full)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            soil_gitmyc::overlay::watch_overlay(
                &mut store,
                &repo,
                &name,
                &prefix,
                &owner,
                debounce_ms,
                max_wait_ms,
                stop,
                |event| match serde_json::to_string(&event) {
                    Ok(line) => println!("{line}"),
                    Err(error) => eprintln!("watch event encode: {error}"),
                },
            )?;
            Ok(())
        }
        Command::OverlayResume {
            vfs,
            repo,
            name,
            path,
            prefix,
        } => {
            let root = vfs_root(&vfs);
            let mut store = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Full)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let report = soil_gitmyc::overlay::resume(&mut store, &repo, &name, &path, &prefix)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Command::OverlayFold {
            vfs,
            repo,
            name,
            message,
            push,
            refs,
        } => {
            let root = vfs_root(&vfs);
            let mut store = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Full)
                .with_context(|| format!("open vfs {}", root.display()))?;
            match soil_gitmyc::overlay::fold_with_refs(
                &mut store,
                &repo,
                &name,
                &message,
                &push,
                refs.as_deref(),
            ) {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                    Ok(())
                }
                Err(error) => {
                    eprintln!("{}", error.to_json());
                    std::process::exit(2);
                }
            }
        }
        Command::OverlayStatus { vfs, repo, name } => {
            let root = vfs_root(&vfs);
            let store = fungos_vfs::Vfs::open_with_role(&root, fungos_vfs::NodeRole::Full)
                .with_context(|| format!("open vfs {}", root.display()))?;
            let report = soil_gitmyc::overlay::status(&store, &repo, &name)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Command::ForgePrList {
            config,
            desktop,
            repo,
            endpoint,
            head,
            geode_socket,
        } => {
            let forge = load_forge(&config, &geode_socket)?;
            let receipt = forge.list_pulls(&desktop, &repo, &endpoint, &head)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Command::ForgePrCreate {
            config,
            desktop,
            repo,
            endpoint,
            head,
            base,
            title,
            body_file,
            geode_socket,
        } => {
            let forge = load_forge(&config, &geode_socket)?;
            let body = std::fs::read_to_string(expand_path(&body_file))
                .with_context(|| format!("read {}", body_file.display()))?;
            let receipt =
                forge.create_pull(&desktop, &repo, &endpoint, &head, &base, &title, &body)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Command::ForgePrMerge {
            config,
            desktop,
            repo,
            endpoint,
            pr,
            method,
            expected_head,
            expected_base,
            geode_socket,
        } => {
            let forge = load_forge(&config, &geode_socket)?;
            let receipt = forge.merge_pull(
                &desktop,
                &repo,
                &endpoint,
                pr,
                &method,
                expected_head.as_deref(),
                expected_base.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Command::ForgeMirrorSync {
            config,
            desktop,
            repo,
            endpoint,
            geode_socket,
        } => {
            let forge = load_forge(&config, &geode_socket)?;
            let receipt = forge.sync_mirror(&desktop, &repo, &endpoint)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }

        Command::ForgeRepoCreate {
            config,
            desktop,
            repo,
            endpoint,
            description,
            public,
            geode_socket,
        } => {
            let forge = load_forge(&config, &geode_socket)?;
            let receipt =
                forge.create_repo(&desktop, &repo, &endpoint, description.as_deref(), public)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Command::ForgeFetch {
            config,
            desktop,
            repo,
            endpoint,
            local,
            geode_socket,
            refspecs,
        } => {
            let forge = load_forge(&config, &geode_socket)?;
            let receipt =
                forge.git_fetch(&desktop, &repo, &endpoint, &expand_path(&local), &refspecs)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Command::ForgePush {
            config,
            desktop,
            repo,
            endpoint,
            local,
            branch,
            geode_socket,
        } => {
            let forge = load_forge(&config, &geode_socket)?;
            let receipt =
                forge.git_push(&desktop, &repo, &endpoint, &expand_path(&local), &branch)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Command::ForgeCredHelper { action } => soil_gitmyc::forge_github::cred_helper(&action),
        Command::Join {
            repo,
            expected,
            message,
            commits,
        } => {
            let local = LocalRepo::open(&repo)?;
            let joined = local.join(&commits, expected.as_deref(), &message)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ok": true,
                    "repo": repo,
                    "target_head": expected,
                    "join_commit": joined,
                    "commits": commits,
                    "message": message
                }))?
            );
            Ok(())
        }
    }
}

fn keygen(key: &str) -> Result<()> {
    let path = expand(key);
    if path.exists() {
        bail!(
            "{} already exists; refusing to overwrite a signing key",
            path.display()
        );
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| anyhow::anyhow!("read system entropy: {error}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, capability::hex(&bytes))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    let signing = SigningKey::from_bytes(&bytes);
    println!("{}", capability::hex(signing.verifying_key().as_bytes()));
    Ok(())
}

fn read_upstream_token(inline: String, file: Option<PathBuf>) -> Result<String> {
    let token = match file {
        Some(path) => std::fs::read_to_string(expand_path(&path))
            .with_context(|| format!("read {}", path.display()))?
            .trim()
            .to_string(),
        None => inline,
    };
    if token.is_empty() {
        bail!(
            "an upstream token is required: the façade borrows the forge's credential so callers never hold one"
        );
    }
    Ok(token)
}

fn vfs_root(name: &str) -> PathBuf {
    let path = expand_path(&PathBuf::from(name));
    if path.components().count() > 1 || path.is_absolute() {
        return path;
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    data.join("soil/vfs").join(name)
}

fn expand(path: &str) -> PathBuf {
    expand_path(&PathBuf::from(path))
}

fn expand_path(path: &PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    path.clone()
}

fn load_key(path: &str) -> Result<SigningKey> {
    let path = expand(path);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("read signing key {}", path.display()))?;
    let bytes = unhex(text.trim())
        .with_context(|| format!("signing key {} is not 32 bytes of hex", path.display()))?;
    Ok(SigningKey::from_bytes(&bytes))
}

fn unhex(value: &str) -> Result<[u8; 32]> {
    if value.len() != 64 {
        bail!("expected 64 hex characters, got {}", value.len());
    }
    let mut bytes = [0u8; 32];
    for (index, chunk) in value.as_bytes().chunks(2).enumerate() {
        bytes[index] = u8::from_str_radix(std::str::from_utf8(chunk)?, 16)?;
    }
    Ok(bytes)
}

fn load_forge(
    config: &PathBuf,
    geode_socket: &str,
) -> Result<soil_gitmyc::forge_github::ForgeGithub> {
    let text = std::fs::read_to_string(expand_path(config))
        .with_context(|| format!("read forge config {}", config.display()))?;
    let config: soil_gitmyc::forge_policy::ForgeConfig =
        serde_json::from_str(&text).context("parse forge config")?;
    soil_gitmyc::forge_github::ForgeGithub::new(config, expand(geode_socket))
}
