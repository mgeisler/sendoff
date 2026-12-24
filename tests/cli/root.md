# Root CLI Tests

Ensure the built `sendoff` binary is on `PATH`:

```scrut
$ export PATH="$PATH:$TESTDIR/../../target/debug"
```

Print version:

```scrut
$ sendoff --version
sendoff 0.0.1
```

Invoke without subcommand:

```scrut
$ sendoff 2>&1
Error: missing subcommand (try --help)
[1]
```
