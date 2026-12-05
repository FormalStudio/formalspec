//! `.github/workflows/fspec-packages.yml`: builds every `git(...)` package on a runner of each
//! platform a host declares and pushes the result to `ghcr.io/<owner>/fspec-cache`.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use fspec_core::engine;
use fspec_core::resource::{Host, Resource, Source};

/// `(package, platform)` for every `git(...)` package a host declares, sorted. A spec with the
/// engine in it gets the engine for every host's platform: a Mac leaves the package out, and
/// without a cached build each engine upgrade compiles on the Mac.
pub fn jobs(hosts: &[Host]) -> Vec<(String, String)> {
    let mut all: BTreeSet<_> = hosts
        .iter()
        .flat_map(|h| {
            h.declared().filter_map(move |r| match r {
                Resource::Pkg(p) if matches!(p.source, Source::Git { .. }) => {
                    Some((p.name.clone(), h.platform.clone()))
                }
                _ => None,
            })
        })
        .collect();
    if all.iter().any(|(name, _)| name == engine::NAME) {
        all.extend(hosts.iter().map(|h| (engine::NAME.to_string(), h.platform.clone())));
    }
    all.into_iter().collect()
}

fn runner(platform: &str) -> Result<&'static str> {
    Ok(match platform {
        "x86_64-linux" => "ubuntu-24.04",
        "aarch64-linux" => "ubuntu-24.04-arm",
        "aarch64-darwin" => "macos-26",
        other => {
            bail!("no CI runner for platform {other}, the cache builds x86_64-linux, aarch64-linux and aarch64-darwin")
        }
    })
}

pub const PATH: &str = ".github/workflows/fspec-packages.yml";

/// `spec` is the spec file relative to the repo root, which is where the workflow lives. `branch`
/// is the one whose pushes rebuild the cache: the spec can live on a branch other than main.
pub fn workflow(jobs: &[(String, String)], spec: &str, branch: &str) -> Result<String> {
    if jobs.is_empty() {
        bail!("no host declares a git(...) package, there is nothing to cache");
    }
    let mut matrix = String::new();
    for (pkg, platform) in jobs {
        matrix
            .push_str(&format!("          - {{ pkg: {pkg}, platform: {platform}, runner: {} }}\n", runner(platform)?));
    }
    let dir = spec.rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_default();
    Ok(format!(
        r#"name: fspec packages

on:
  push:
    branches: [{branch}]
    paths: ["{dir}fspec.lock", "{dir}patches/**", "{dir}**.star"]
  pull_request:
    paths: ["{dir}fspec.lock", "{dir}patches/**", "{dir}**.star"]
  workflow_dispatch:

permissions:
  contents: read
  packages: write

jobs:
  build:
    name: ${{{{ matrix.pkg }}}} (${{{{ matrix.platform }}}})
    # Builds the nightly lock update before it merges, so the cache holds its artifacts. Other
    # pull requests run without package write access.
    if: github.event_name != 'pull_request' || github.head_ref == 'fspec/update-lock'
    runs-on: ${{{{ matrix.runner }}}}
    strategy:
      fail-fast: false
      matrix:
        include:
{matrix}    steps:
      - uses: actions/checkout@v4
      - uses: oras-project/setup-oras@v1
      - name: Install fspec
        run: cargo install --locked --git {repo} fspec
      - name: Build and push
        env:
          # GITHUB_TOKEN reads only this repository; a git(...) source in another private one needs this.
          FSPEC_GIT_TOKEN: ${{{{ secrets.FSPEC_GIT_TOKEN }}}}
          TOKEN: ${{{{ secrets.GITHUB_TOKEN }}}}
        run: |
          if [ -n "$FSPEC_GIT_TOKEN" ]; then
            git config --global url."https://x-access-token:$FSPEC_GIT_TOKEN@github.com/".insteadOf https://github.com/
          fi
          owner=$(echo "${{{{ github.repository_owner }}}}" | tr '[:upper:]' '[:lower:]')
          echo "$TOKEN" | oras login ghcr.io -u "${{{{ github.actor }}}}" --password-stdin
          # The tag names the commit, patches and recipe, so a build already pushed is skipped.
          repo="ghcr.io/$owner/fspec-cache/${{{{ matrix.pkg }}}}"
          tag=$(fspec --spec {spec} build --pkg ${{{{ matrix.pkg }}}} --platform ${{{{ matrix.platform }}}} --out out --tag)
          if oras manifest fetch --descriptor "$repo:$tag" >/dev/null 2>&1; then
            echo "$repo:$tag is already built"
            exit 0
          fi
          fspec --spec {spec} build --pkg ${{{{ matrix.pkg }}}} --platform ${{{{ matrix.platform }}}} --out out
          cd out
          oras push "$repo:$(cat tag)" \
            "${{{{ matrix.pkg }}}}-${{{{ matrix.platform }}}}.tar.zst:application/vnd.fspec.package.v1.tar+zstd"

  record:
    # Without the digests in the lock a host compiles what CI already built. A push made with
    # GITHUB_TOKEN starts no workflow, so this commit does not rebuild the cache.
    needs: build
    if: always() && github.event_name != 'pull_request'
    runs-on: ubuntu-24.04
    concurrency: fspec-record
    permissions:
      contents: write
      packages: read
    steps:
      - uses: actions/checkout@v4
        with:
          ref: {branch}
      - uses: oras-project/setup-oras@v1
      - name: Install fspec
        run: cargo install --locked --git {repo} fspec
      - name: Record the digests
        env:
          TOKEN: ${{{{ secrets.GITHUB_TOKEN }}}}
        run: |
          echo "$TOKEN" | oras login ghcr.io -u "${{{{ github.actor }}}}" --password-stdin
          # A failed build leaves its tag missing and the command failing; the digests that did
          # resolve are still saved.
          fspec --spec {spec} update --cache || true
      - uses: stefanzweifel/git-auto-commit-action@d0b01107b5db882071f96de5dd4b54961ea93f4c # v7.2.1
        with:
          commit_message: "chore: record the cache digests"
          file_pattern: {dir}fspec.lock
          branch: {branch}
"#,
        repo = env!("CARGO_PKG_REPOSITORY"),
    ))
}

#[cfg(test)]
mod tests;
