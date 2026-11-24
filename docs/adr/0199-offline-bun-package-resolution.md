# 0199 — Read Bun's installed package cache without running its installer

Bun can import packages from outside a workspace even when there is no enclosing `node_modules`.
The version is a package-manager decision: the npm registry manifest supplies dist-tags and publish
times, and `bunfig.toml` may exclude recent releases. Directory names and filesystem timestamps do
not contain that information. Searching the process's working directory would also give external
extensions access to the wrong dependency tree.

Read Bun's versioned registry manifest locally, select the version, then use the ordinary package
resolver against that one installed directory. A missing manifest, unsupported format, ineligible
release, or missing selected package is a miss, not permission to install, downgrade, or ignore a
release-age policy. No subprocess, network request, lockfile mutation, or dependency-cache write is
part of resolution.

Approve `toml` (parsing only) for the resolver's Bun configuration, and `semver` for version values
and precedence. npm range syntax is not Cargo `VersionReq` syntax; the resolver interprets its
comparators separately. This approval does not extend to a package manager or installer dependency.
