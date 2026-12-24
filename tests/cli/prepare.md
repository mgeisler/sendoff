# Prepare CLI Tests

Isolate environment and ensure the built `sendoff` binary is on `PATH`:

```scrut
$ mkdir -p bin && export PATH="$PWD/bin:$PATH:$TESTDIR/../../target/debug" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GITHUB_REPOSITORY="" GITHUB_ACTOR="" GITHUB_OUTPUT="" GITHUB_TOKEN="" GH_TOKEN=""
```

Reject an invalid tag template:

```scrut
$ sendoff prepare 0.1.0 --repo owner/repo --git-name Bot --git-email bot@example.com --tag-template "no-placeholder" 2>&1
Error: invalid tag template "no-placeholder": must contain {version}
[1]
```

Fail outside a Git repository:

```scrut
$ mkdir empty-dir && (cd empty-dir && sendoff prepare 0.1.0 2>&1)
Error: */empty-dir is not a Git repository (glob)
[1]
```

Fail when repository slug cannot be determined:

```scrut
$ mkdir repo-errors && cd repo-errors && git init -q -b main && git -c user.name=Test -c user.email=test@example.com commit -q --allow-empty -m "Initial" && sendoff prepare 0.1.0 2>&1
Error: could not determine GitHub repository; pass --repo owner/name or set GITHUB_REPOSITORY
[1]
```

Fail when Git author identity is not configured:

```scrut
$ sendoff prepare 0.1.0 --repo owner/repo 2>&1
Error: Git author identity is not configured; pass --actor or --git-name and --git-email
[1]
```

Fail in generic mode without an existing version tag:

```scrut
$ sendoff prepare minor --repo owner/repo --git-name Bot --git-email bot@example.com 2>&1
Error: no existing version tag matching tag-template "{version}" found in repository
[1]
```

Fail on detached HEAD without an explicit target:

```scrut
$ git tag 0.1.0 && git checkout -q --detach HEAD && sendoff prepare --repo owner/repo --git-name Bot --git-email bot@example.com 2>&1
Error: HEAD is detached; pass an explicit version target or check out a release-* branch
[1]
```

Fail when the target release tag already exists:

```scrut
$ git checkout -q main && git tag 0.2.0 && sendoff prepare 0.1.0 --repo owner/repo --git-name Bot --git-email bot@example.com 2>&1
Error: release tag "0.1.0" already exists
[1]
```

Return to the test root directory:

```scrut
$ cd ..
```

Rust project no-op when already at the target version:

```scrut
$ mkdir -p rust-noop/src && cd rust-noop && git init -q -b main
```

```scrut
$ cat <<'EOF' > Cargo.toml
> [package]
> name = "my-crate"
> version = "0.1.0"
> edition = "2024"
> EOF
```

```scrut
$ touch src/lib.rs && git add Cargo.toml src/lib.rs && git -c user.name=Test -c user.email=test@example.com commit -q -m "Initial"
```

```scrut
$ sendoff prepare 0.1.0 --repo owner/my-crate --git-name Bot --git-email bot@example.com
No release changes prepared for my-crate (0.1.0)
```

```scrut
$ cd ..
```

Install a mock `gh` CLI for end-to-end `prepare` tests:

```scrut
$ cat <<'EOF' > bin/gh
> #!/usr/bin/env bash
> set -eu
> endpoint="${@: -1}"
> case "$endpoint" in
>   /repos/owner/app)
>     echo '{"id":1,"name":"app","full_name":"owner/app","default_branch":"main","html_url":"https://github.com/owner/app"}'
>     ;;
>   /search/issues)
>     echo '[{"items":[{"number":42,"title":"Add feature X","html_url":"https://github.com/owner/app/pull/42"}]}]'
>     ;;
>   /repos/owner/app/pulls/42)
>     echo '{"number":42,"title":"Add feature X","body":null,"html_url":"https://github.com/owner/app/pull/42","state":"closed","merged_at":"2026-12-23T12:00:00Z","merge_commit_sha":null,"head":{"ref":"feature-x","sha":"abc"},"base":{"ref":"main","sha":"def"}}'
>     ;;
>   /repos/owner/app/commits/*/pulls)
>     echo '[{"number":43,"title":"Fix bug in 0.2.0","body":null,"html_url":"https://github.com/owner/app/pull/43","state":"closed","merged_at":"2026-12-24T10:00:00Z","merge_commit_sha":null,"head":{"ref":"fix-bug","sha":"111"},"base":{"ref":"release-0.2.0","sha":"222"}}]'
>     ;;
>   *)
>     echo "unexpected gh endpoint: $endpoint" >&2
>     exit 1
>     ;;
> esac
> EOF
```

```scrut
$ chmod +x bin/gh
```

Prepare a generic release from `main` with tag template, changelog, and
`GITHUB_OUTPUT`:

```scrut
$ mkdir generic-release && cd generic-release && git init -q -b main && git remote add origin https://github.com/owner/app.git
```

```scrut
$ cat <<'EOF' > CHANGELOG.md
> # Changelog
> 
> ## Version 0.1.0 (2026-12-01)
> 
> - Initial release.
> EOF
```

```scrut
$ git add CHANGELOG.md && git -c user.name=Test -c user.email=test@example.com commit -q -m "Initial" && git update-ref refs/remotes/origin/main HEAD && git tag v0.1.0
```

```scrut
$ GITHUB_OUTPUT="$PWD/github_output.txt" sendoff prepare minor --tag-template "v{version}" --date 2026-12-24 --git-name Bot --git-email bot@example.com
Prepared app 0.1.0 -> 0.2.0
```

```scrut
$ git rev-parse --abbrev-ref HEAD
release-0.2.0
```

```scrut
$ git log -1 --format=%s
Update changelog for version 0.2.0
```

```scrut
$ cat CHANGELOG.md
# Changelog

## Version 0.2.0 (2026-12-24)

- [#42](https://github.com/owner/app/pull/42): Add feature X

## Version 0.1.0 (2026-12-01)

- Initial release.
```

```scrut
$ grep -E '^(prepared|name|old-version|new-version)=' github_output.txt
prepared=true
name=app
old-version=0.1.0
new-version=0.2.0
```

```scrut
$ cd ..
```

Append a stabilization PR on a `release-*` branch:

```scrut
$ mkdir -p rust-stabilize/src && cd rust-stabilize && git init -q -b release-0.2.0
```

```scrut
$ cat <<'EOF' > Cargo.toml
> [package]
> name = "app"
> version = "0.2.0"
> edition = "2024"
> EOF
```

```scrut
$ cat <<'EOF' > CHANGELOG.md
> # Changelog
> 
> ## Version 0.2.0 (2026-12-24)
> 
> - [#42](https://github.com/owner/app/pull/42): Add feature X
> EOF
```

```scrut
$ touch src/lib.rs && git add Cargo.toml src/lib.rs CHANGELOG.md && git -c user.name=Test -c user.email=test@example.com commit -q -m "Prepare 0.2.0"
```

```scrut
$ sendoff prepare --repo owner/app --git-name Bot --git-email bot@example.com
No release changes prepared for app (0.2.0)
```

```scrut
$ git log -1 --format=%s
Update changelog for #43
```

```scrut
$ cat CHANGELOG.md
# Changelog

## Version 0.2.0 (2026-12-24)

- [#42](https://github.com/owner/app/pull/42): Add feature X
- [#43](https://github.com/owner/app/pull/43): Fix bug in 0.2.0
```

```scrut
$ cd ..
```
