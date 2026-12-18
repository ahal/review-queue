# review-queue (`rq`)

Lists the code reviews waiting on you from GitHub and Mozilla Phabricator, and checks them
out as git worktrees or jj workspaces.

## Install

```sh
cargo install review-queue
```

Runs on Linux, macOS and Windows.

Phabricator support needs [`moz-phab`](https://github.com/mozilla-conduit/review).

## Usage

```
rq                      # same as `rq show`
rq show [--all] [--plain] [--json]
rq fetch <id>           # create a workspace for a review
rq sync [--source gh|phab] [--dry-run]
rq path <id>            # print a review's workspace path
rq repo list|rm <url>   # manage canonical repos
rq shell-init <bash|zsh|fish>
```

Ids look like `phab/D12345` or `gh/owner/repo/42`. A unique prefix of the id (`D123`) or PR
number (`42`) also works.

`rq show` opens a TUI on a terminal and prints a table otherwise:

| Key | Action |
|---|---|
| `j`/`k` | move |
| `h`/`l` | collapse/expand details |
| Enter | pick an open target |
| `o` | open in browser |
| `f` | fetch a workspace |
| `d` | delete a workspace (or cancel a fetch) |
| `r` | sync and reload |
| `?` | help |
| `q`/Esc | quit |

`rq sync` updates existing workspaces and removes them once their whole stack resolves. It
never prompts. A workspace you delete stays deleted until you fetch it again.

`eval "$(rq shell-init zsh)"` adds an `rqcd` function that picks a review with `fzf` and `cd`s
into its workspace (needs `jq` and `fzf`).

## Configuration

`config.toml` lives in the platform's config directory, or pass `--config` (or set `RQ_CONFIG`).
All keys are optional, and a missing file means all defaults. With no `[source.*]` table, both
GitHub and Mozilla's Phabricator are enabled with their defaults; configure either one to use only
the ones listed.

| Platform | Config file                                               | Data (`data_dir`)                                |
| -------- | --------------------------------------------------------- | ------------------------------------------------ |
| Linux    | `$XDG_CONFIG_HOME/review-queue/config.toml` (`~/.config`) | `$XDG_DATA_HOME/review-queue` (`~/.local/share`) |
| macOS    | `~/Library/Application Support/review-queue/config.toml`  | `~/Library/Application Support/review-queue`     |
| Windows  | `%LOCALAPPDATA%/review-queue/config/config.toml`          | `%LOCALAPPDATA%/review-queue/data`               |

Note for Windows users: Windows limits paths to 260 characters by default.
Our default location for repo paths can overrun this -- as of the time of this
writing, the longest path in mozilla-central is 214 characters.  Set `data_dir`
to a shorter path if `rq` shows an error about path length.  Write it with
forward slashes (`data_dir = "C:/rq"`) or single quotes (`data_dir = 'C:\rq'`),
since TOML reads a backslash inside double quotes as an escape.  Be conscious of
permissions for paths you use.  For example, remember that the drive root
folder is typically accessible by all users on the machine.

```toml
workdir = "~/dev"           # existing checkouts here are used instead of cloning
# auto_clone = true         # clone missing repos without asking
# auto_workspace = true     # sync creates a workspace for every queued review
# sort = "modified"         # oldest first instead of by id ("id"); `s` toggles it in the TUI
# data_dir = "~/.local/share/review-queue"  # default: see the table above

[source.github]
# token / token_cmd; falls back to $GITHUB_TOKEN, then `gh auth token`
# api_url = "https://github.example.com/api/v3"
ignore_repos = ["mozilla/some-noisy-repo"]
# ignore_authors = []
# ignore_teams = []
# include_drafts = false

[source.moz-phab]
url = "https://phabricator.services.mozilla.com"
# token / token_cmd; falls back to ~/.arcrc (%APPDATA%/.arcrc on Windows)
# include_groups = true
```

### Open targets

Enter opens a picker of targets. `browser` is built in, and so is `lrv` when
[`lrv`](https://github.com/padenot/lrv) is on `PATH` (it opens the whole stack). Both accept only
`description` and `key`; `lrv` also accepts `wait`, and `command` (with `workspace`) to replace
its invocation. Add your own:

```toml
[targets.lrv]
key = "v"

[targets.diffview]
command = "nvim +DiffviewOpen"   # run via sh -c (cmd /c on Windows)
key = "D"                        # optional; j k h l q d f r s ? are reserved
workspace = true                 # default: fetch first and run in the workspace
wait = true                      # default: suspend the TUI until it exits
```

Commands get `RQ_REVIEW`, `RQ_SOURCE`, `RQ_ID` and `RQ_URL`, plus `RQ_WORKSPACE` and
`RQ_SERIES` (the stack's jj revset or git `base..tip`) when run in a workspace.

When a `wait = true` target exits, rq asks the source whether the review and the rest of its stack
are still waiting on you, and drops any you acted on (say, approved in lrv) without a full sync.

## License

MPL-2.0
