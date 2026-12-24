# Changelog CLI Tests

Ensure the built `sendoff` binary is on `PATH`:

```scrut
$ export PATH="$PATH:$TESTDIR/../../target/debug"
```

Extract from default `CHANGELOG.md`:

```scrut
$ cat <<'EOF' > CHANGELOG.md
> # Changelog
> 
> ## Version 0.2.0 (2026-12-01)
> 
> - Second release.
> 
> ## Version 0.1.0
> 
> - Initial release.
> EOF
```

```scrut
$ sendoff changelog extract 0.2.0
- Second release.
```

```scrut
$ sendoff changelog extract 0.1.0
- Initial release.
```

Extract from custom file and heading level:

```scrut
$ cat <<'EOF' > RELEASE_NOTES.md
> # Notes
> 
> ### Version 1.0.0 - 2026-12-15
> 
> - Major release.
> EOF
```

```scrut
$ sendoff changelog extract 1.0.0 --file RELEASE_NOTES.md --heading-level "###"
- Major release.
```

Extract error cases:

```scrut
$ sendoff changelog extract 9.9.9 2>&1
Error: version "9.9.9" not found in changelog
[1]
```

```scrut
$ sendoff changelog extract 0.1.0 --file missing.md 2>&1
Error: failed to read missing.md

Caused by:
    No such file or directory (os error 2)
[1]
```

```scrut
$ sendoff changelog extract 0.1.0 --heading-level "invalid" 2>&1
Error: invalid Markdown heading level: "invalid"
[1]
```

Update inserts a new version section and updates an existing one:

```scrut
$ sendoff changelog update 0.3.0 --date 2026-12-20 --body "- Third release."
```

```scrut
$ sendoff changelog extract 0.3.0
- Third release.
```

```scrut
$ sendoff changelog update 0.3.0 --date 2026-12-21 --body "- Updated third release."
```

```scrut
$ cat CHANGELOG.md
# Changelog

## Version 0.3.0 (2026-12-21)

- Updated third release.

## Version 0.2.0 (2026-12-01)

- Second release.

## Version 0.1.0

- Initial release.
```

Update with custom file and heading level without a date:

```scrut
$ sendoff changelog update 1.1.0 --file RELEASE_NOTES.md --heading-level "###" --body "- Minor update."
```

```scrut
$ sendoff changelog extract 1.1.0 --file RELEASE_NOTES.md --heading-level "###"
- Minor update.
```

Update error cases:

```scrut
$ sendoff changelog update 0.4.0 --file missing.md --body "- Nope." 2>&1
Error: failed to read missing.md

Caused by:
    No such file or directory (os error 2)
[1]
```

```scrut
$ sendoff changelog update 0.4.0 --heading-level "bad" --body "- Nope." 2>&1
Error: invalid Markdown heading level: "bad"
[1]
```
