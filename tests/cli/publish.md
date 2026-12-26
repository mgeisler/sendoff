# Publish CLI Tests

Isolate environment and ensure the built `sendoff` binary is on `PATH`:

```scrut
$ mkdir -p bin && export PATH="$PWD/bin:$PATH:$TESTDIR/../../target/debug" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GITHUB_REPOSITORY="" GITHUB_OUTPUT="" GITHUB_TOKEN="" GH_TOKEN="" CARGO_REGISTRY_TOKEN=""
```

Reject an invalid tag template:

```scrut
$ sendoff publish 0.1.0 --repo owner/repo --tag-template "no-placeholder" --force 2>&1
Error: invalid tag template "no-placeholder": must contain {version}
[1]
```

Reject an empty release name template:

```scrut
$ sendoff publish 0.1.0 --repo owner/repo --release-name-template "   " --force 2>&1
Error: invalid release name template "   ": must not be empty
[1]
```

Fail outside a Git repository:

```scrut
$ mkdir empty-dir && (cd empty-dir && sendoff publish 0.1.0 --force 2>&1)
Error: */empty-dir is not a Git repository (glob)
[1]
```

Fail when repository slug cannot be determined:

```scrut
$ mkdir repo-errors && cd repo-errors && git init -q -b main && git -c user.name=Test -c user.email=test@example.com commit -q --allow-empty -m "Initial" && sendoff publish 0.1.0 --force 2>&1
Error: could not determine GitHub repository; pass --repo owner/name or set GITHUB_REPOSITORY
[1]
```

Fail on detached HEAD without `--base` or `--force`:

```scrut
$ git checkout -q --detach HEAD && sendoff publish --repo owner/repo 2>&1
Error: HEAD is detached; check out a branch, pass --base, or pass --force
[1]
```

Return to the test root directory:

```scrut
$ cd ..
```

Install a mock `gh` CLI for end-to-end `publish` tests:

```scrut
$ cat <<'EOF' > bin/gh
> #!/usr/bin/env bash
> set -eu
> method=""
> prev=""
> for arg in "$@"; do
>   if [ "$prev" = "--method" ]; then method="$arg"; fi
>   prev="$arg"
>   endpoint="$arg"
> done
> case "$method:$endpoint" in
>   GET:/repos/owner/app/commits/*/pulls)
>     echo '[]'
>     ;;
>   GET:/repos/owner/app/releases/tags/v0.2.0)
>     echo 'gh: Not Found (HTTP 404)' >&2
>     exit 1
>     ;;
>   POST:/repos/owner/app/releases)
>     cat >/dev/null
>     echo '{"id":10,"tag_name":"v0.2.0","name":"app 0.2.0","html_url":"https://github.com/owner/app/releases/tag/v0.2.0","prerelease":false,"draft":false}'
>     ;;
>   *)
>     echo "unexpected gh request: $method $endpoint" >&2
>     exit 1
>     ;;
> esac
> EOF
```

```scrut
$ chmod +x bin/gh
```

Skip publish cleanly when the commit is not a merged release PR:

```scrut
$ git init -q --bare remote.git && mkdir generic-publish && cd generic-publish && git init -q -b main && git remote add origin ../remote.git
```

```scrut
$ cat <<'EOF' > CHANGELOG.md
> # Changelog
> 
> ## Version 0.2.0 (2026-12-24)
> 
> - Shipped 0.2.0.
> EOF
```

```scrut
$ git add CHANGELOG.md && git -c user.name=Test -c user.email=test@example.com commit -q -m "Release 0.2.0" && git push -q origin main
```

```scrut
$ sendoff publish --repo owner/app
Skipped publish: commit is not a merged release PR
```

Publish a generic tag-only release with `--force`, custom `--tag-template`, and
`GITHUB_OUTPUT`:

```scrut
$ GITHUB_OUTPUT="$PWD/github_output.txt" sendoff publish 0.2.0 --repo owner/app --tag-template "v{version}" --force
Published release v0.2.0: https://github.com/owner/app/releases/tag/v0.2.0
```

```scrut
$ git tag -l
v0.2.0
```

```scrut
$ grep -E '^(published|crate-published|tag-created|release-created|version|tag|release-url)=' github_output.txt
published=true
crate-published=false
tag-created=true
release-created=true
version=0.2.0
tag=v0.2.0
release-url=https://github.com/owner/app/releases/tag/v0.2.0
```

```scrut
$ cd ..
```
