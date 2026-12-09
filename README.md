# SourceDriver (`sd`)

Git-like CLI version control backed by Google Drive.

## Installation

```bash
cargo install sourcedriver
```

This installs the `sd` binary.

## Quick Start

1. Configure your Google Cloud Desktop OAuth credentials and sign in:

```bash
sd auth setup --from-json client_secret_xxx.json
sd auth login
```

2. Initialize a repository or clone an existing one from Drive:

```bash
sd init --remote          # Initialize current directory and create Drive folder
sd clone <target> [dir]   # Clone by repo name, folder ID, or Drive URL
```

3. Daily workflow (no staging area; local commits are drafts squashed on `sd publish`):

```bash
sd status [--remote]
sd diff [rev]
sd commit -m "work in progress"
sd amend [-m "updated message"]
sd uncommit
sd drafts
sd restore [--all | <paths...>]
sd publish [-a] -m "Release feature" [--description "..."]
sd pull
```

4. Branches, merging, inspection, config, and recovery:

```bash
sd branch [name] [-d <name>]
sd checkout [-b] <target>
sd merge <branch> | --abort
sd resolve <paths...>
sd show [rev]
sd log [--oneline] [-n <count>]
sd config [list | get <key> | set <key> <value>]
sd unlock [--force]
sd doctor [--recover]
```
