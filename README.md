# mcyenc

[![CI](https://github.com/pro-to-co-ls/mcyenc/actions/workflows/ci.yml/badge.svg)](https://github.com/pro-to-co-ls/mcyenc/actions/workflows/ci.yml)
[![Coverage Status](https://coveralls.io/repos/github/pro-to-co-ls/mcyenc/badge.svg?branch=main)](https://coveralls.io/github/pro-to-co-ls/mcyenc?branch=main)
[![Release](https://img.shields.io/github/v/release/pro-to-co-ls/mcyenc)](https://github.com/pro-to-co-ls/mcyenc/releases/latest)
[![License](https://img.shields.io/github/license/pro-to-co-ls/mcyenc)](LICENSE)

Uploads every folder below a parent folder to Usenet, each as one encrypted
post, and writes an NZB for it. It takes no arguments: it asks for the server
login and the folders, then works through the tree by itself and skips what
it has uploaded before.

A post is a 7z archive (AES-256, file names encrypted, random password) with
PAR2 recovery files for 10% of it. Its name, poster and message IDs are
random. TLS always, through a SOCKS5 proxy if one is set.

## Install

Take the archive for your system from the
[releases](https://github.com/pro-to-co-ls/mcyenc/releases) and put `mcyenc`
on your `PATH`. The Linux build needs glibc 2.39 or newer. Or build it with
`make build`.

## Use

```
mcyenc
```

1. **Server**: host, port, username, password, connections, newsgroups, and
   a SOCKS5 proxy if you use one.
2. **Folders**: the parent folder, the folder for the NZBs, and a staging
   folder for the post in progress.
3. Enter starts the upload. Posted articles cannot be removed.

`q` stops. The next start continues where it stopped.

Below the parent folder, the first folder that directly holds a file is one
post, with everything under it. For each post the NZB folder gets
`<hash>.nzb`, which holds the archive's password, and `<hash>.txt` with the
full path of every file in it. The hash is what to search for on an indexer.
On Linux and macOS only your user can read the two files.

## Files

| | Linux and macOS | Windows |
|---|---|---|
| Settings | `~/.config/mcyenc/config.toml` | `%APPDATA%\mcyenc\config.toml` |
| State and log | `~/.local/state/mcyenc/` | `%LOCALAPPDATA%\mcyenc\state\` |
| Staging, unless set | `~/.cache/mcyenc/staging` | `%LOCALAPPDATA%\mcyenc\staging` |

- `config.toml` holds the server password as text.
- `done.jsonl` in the state folder lists every uploaded folder. To upload
  one again, remove its line.
- `posts/` in the state folder holds the post in progress. To give it up,
  delete its two files there and its folder in staging.

## Development

```
make fmt lint test coverage
```

The tests use `7zz` and `par2` where they are installed, and `make coverage`
needs both. `make test-live` uploads 1 MB to `alt.binaries.test` with the
saved login.

A tag `v*` builds the releases for Linux, macOS and Windows. `mcyenc
--version` prints the tag.
