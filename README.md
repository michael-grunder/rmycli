# rmycli

A Rust Redis shell with live command help, metadata-driven argument completion,
type-aware key completion, live reply-size hints, and opt-in safe reads.

### Highlights

- **Live command help**: Discovers `COMMAND` and `COMMAND DOCS` from the
  connected server for inline argument hints, `F1` help, and `HELP`, with the
  official Redis catalog bundled as a labeled fallback.
- **Type-aware key & config completion**: Completes keys using bounded,
  cancellable `SCAN` with key-spec positions and type filters—never `KEYS`—plus
  Tab completion for `CONFIG GET` and `CONFIG SET` parameter names.
- **Live reply-size hints & safe reads**: Shows live counts such as
  `[3 members]` or `[~42/500 keys]` while typing, warns before large `LRANGE`
  replies, and provides opt-in safe mode (`Ctrl+X, s` / `S`) to scan sets,
  hashes, and keys or page large list/sorted-set ranges.
- **Server navigation & fuzzy history**: Switch servers interactively with
  `Ctrl+X, c` or `\connect`, complete `MIGRATE` destinations, and search
  persistent per-server history with `Ctrl-R`.
- **Familiar `redis-cli` workflow**: Supports RESP2/RESP3, TLS, Unix sockets,
  saved instances, optional Argon2id/XChaCha20-Poly1305 encrypted credentials,
  cluster `MOVED`/`ASK` and Valkey `REDIRECT` following, JSON/CSV/raw output,
  Lua `--eval`, `--scan`, and shell completions.

### Contents

- [Status](#status)
- [Install and quick start](#install-and-quick-start)
- [Interactive shell](#interactive-shell)
  - [Live help and inline hints](#live-help-and-inline-hints)
  - [Keybindings and local commands](#keybindings-and-local-commands)
  - [Key and configuration completion](#key-and-configuration-completion)
  - [Live reply-size hints](#live-reply-size-hints)
  - [Safe reads and the action prefix](#safe-reads-and-the-action-prefix)
  - [Switching servers and MIGRATE completion](#switching-servers-and-migrate-completion)
  - [Command history and Ctrl-R search](#command-history-and-ctrl-r-search)
- [CLI, scripting, and redis-cli options](#cli-scripting-and-redis-cli-options)
- [Shell completions](#shell-completions)
- [Configuration](#configuration)
  - [Managing settings with rmycli config](#managing-settings-with-rmycli-config)
  - [Named instances and protocol defaults](#named-instances-and-protocol-defaults)
  - [Prompt customization](#prompt-customization)
  - [Hint colors and theming](#hint-colors-and-theming)
- [Saved authentication](#saved-authentication)
  - [Plaintext credential store](#plaintext-credential-store)
  - [Encrypted credential store](#encrypted-credential-store)
- [Reply-size confirmation and session state](#reply-size-confirmation-and-session-state)
- [Compatibility and limits](#compatibility-and-limits)
- [Development](#development)
- [License](#license)

---

## Status

**Implemented:** Interactive shell, live `COMMAND`/`COMMAND DOCS` discovery,
inline argument and reply-size hints, bounded cancellable `SCAN` key completion,
`CONFIG GET`/`SET` parameter completion, `LRANGE` pre-execution confirmation,
opt-in safe reads for `KEYS`/sets/hashes/rank ranges, interactive server
switching and `MIGRATE` destination completion, persistent per-server history
with `Ctrl-R` fuzzy search, RESP3 and idle push display, TLS, cluster and
Valkey redirects, local `config` management, plaintext and encrypted credential
storage, and dynamic shell completions.

**Not yet implemented:** Cluster-wide key discovery, slot-map routing,
replication/RDB transfers, SSH tunnels, OS keychain integration, and
pre-execution confirmation for commands other than `LRANGE`. See
[Compatibility and limits](#compatibility-and-limits) for full details.

---

## Install and quick start

Building from source requires **Rust 1.88 or newer** (current stable
recommended), plus a C compiler and `make` for the bundled libsodium
cryptography library.

```sh
# Install from GitHub (v0.2.0)
cargo install --git https://github.com/michael-grunder/rmycli --tag v0.2.0 --locked

# Or install from a local checkout
cargo install --path . --locked
```

After the maintainer publishes v0.2.0 to crates.io, you can also run
`cargo install rmycli --version 0.2.0 --locked`.

### Connecting

```sh
rmycli
rmycli -3
rmycli -h localhost -p 6379 -n 2
rmycli -s /tmp/redis.sock
rmycli -u redis://localhost:6379/2
rmycli -u rediss://redis.example.com:6379/0
REDISCLI_AUTH=secret rmycli --user alice
```

- `--tls` enables certificate-verified TLS for `-h`/`-p` or upgrades a TCP URI
  without changing host or port. System trust roots are used unless
  `--cacert FILE` or `--cacertdir DIR` supplies PEM CA certificates;
  `--cert FILE --key FILE` supplies a client certificate chain and key;
  `--insecure` explicitly disables verification.
- Explicit `-n`, `--user`, and `-a`/`REDISCLI_AUTH` override URL database and
  credentials. `REDIS_URL` is also supported.
- `-h` selects the host; run `rmycli --help` for all options.

### One-shot and piped execution

```sh
rmycli PING
rmycli --raw GET greeting
printf 'MULTI\nSET greeting "hello world"\nEXEC\n' | rmycli
rmycli --yes LRANGE big-list 0 -1
```

### Input quoting and output formatting

- **Command-line arguments** pass through verbatim from the OS.
- **Interactive and stdin input** support single/double quotes, backslash
  escapes, and `\xHH` byte escapes. Completions round-trip through the same
  parser, preserving spaces, quotes, backslashes, NULs, and non-UTF-8 bytes.
- **Formatted output** double-quotes bulk strings (e.g. `GET foo` displays
  `"bar"`) and escapes terminal control sequences, while status replies such as
  `OK` and `PONG` stay unquoted. RESP3 maps render as `1# "key" => "value"`,
  sets as `1~`, and arrays as `1)`, with aligned nested lines and labeled empty
  collections.
- **Redirected stdout** defaults to raw output (like `redis-cli`); `--no-raw`
  restores formatted output, and `--raw` writes reply bytes verbatim in
  noninteractive mode.
- **Errors**: Redis errors exit noninteractive mode with a nonzero status (with
  or without `-e`). Server errors display the server's message concisely (for
  example, `(error) syntax error`) or its error code if empty; client and
  connection errors keep their full context.

---

## Interactive shell

The shell runs in the normal terminal buffer starting at the current cursor row,
so prior terminal output and command replies stay in your terminal's scrollback
after exit. Redraws are buffered and use synchronized updates where supported.
Fast startup and fast replies suppress transient loading/executing status
messages for 200 ms to avoid flicker.

### Live help and inline hints

On connection, `rmycli` loads [`COMMAND`][command] and
[`COMMAND DOCS`][command-docs]:

- Remaining arguments appear inline in grey (`lrange` shows `key start stop`;
  typing the key updates it to `start stop`). Hints are display-only, hidden
  while editing inside the line, and clipped at the terminal edge.
- Nested alternatives, optional clauses, repeating blocks, subcommands, and
  module commands are derived directly from server metadata.
- The official Redis command catalog is bundled as a labeled fallback when live
  docs are unavailable. When `COMMAND` succeeds, command names follow the live
  catalog.
- Press `F1` (or run `HELP` / `\help`) for a scrollable panel with current
  command documentation, shortcuts, and connection status. Run `HELP command`
  or `HELP @group` to print full syntax, summary, version, group, and
  complexity directly to the terminal.

### Keybindings and local commands

| Key / command | Action |
| --- | --- |
| `Tab` / `Shift-Tab` | Start completion / cycle through popup candidates |
| `Enter` (popup open) | Accept the selected candidate (does **not** execute) |
| `Enter` (no popup) | Submit the command |
| `Ctrl+X`, then `c` | Open server switcher (`Esc` restores your draft) |
| `Ctrl+X`, then `s` | Toggle safe mode for the next Redis command |
| `Ctrl+X`, then `S` | Toggle persistent safe mode until switched off |
| `Ctrl+Enter` | Execute the current command in safe mode (supporting terminals) |
| Hold `Ctrl` | Show `[Ctrl]` in the prompt (with Kitty modifier-event support) |
| `Esc` | Close popup or cancel discovery / confirmation |
| Arrows, `Home`/`End`, `Ctrl-A`/`Ctrl-E` | Move the cursor |
| `Backspace`/`Delete`, `Ctrl-U`/`Ctrl-K` | Delete characters or text before/after the cursor |
| `Up` / `Down` | Browse command history (per-server by default) |
| `Ctrl-R` | Fuzzy search command history |
| `F1` | Toggle help panel (`PageUp`/`PageDown` or `Up`/`Down` to scroll; `Enter` closes) |
| `CLEAR`, `Ctrl-L` | Clear the screen locally without sending a Redis command |
| `Ctrl-C` | Stop a safe read after the current request; send `UNSUBSCRIBE` while subscribed; close an executing/streaming connection; otherwise exit |
| `Ctrl-D`, `\quit`, `\q`, `QUIT`, `EXIT` | Exit |
| `HELP command`, `HELP @group` | Print full command help or list commands in a group |
| `HELP`, `\help` | Open editor help and connection details |
| `\connect`, `\c` | Switch servers interactively |
| `\auth lock\|unlock\|passwd` | Manage the encrypted credential store |
| `\reconnect` | Open a fresh connection and reload metadata |

### Key and configuration completion

Pressing `Tab` in a key position runs bounded, cancellable `SCAN` discovery on
a separate auxiliary connection:

```text
default@127.0.0.1:6379 ❯ LRANGE list:<Tab>
# Auxiliary worker sends: SCAN 0 MATCH list:* COUNT 128 TYPE list
```

- **Key positions** come from Redis key specifications (fixed index, keyword
  starts, keynum counts, ranges, strides), argument trees for unfinished
  commands, legacy first/last/step fields, and `COMMAND GETKEYS` fallback when
  needed.
- **Type hints** filter discovery for lists, hashes, sets, sorted sets,
  streams, strings, bitmaps, and HyperLogLogs. Multi-type, overwrite, and
  unknown module commands stay unfiltered. If the server rejects `SCAN TYPE`,
  discovery retries unfiltered and notes it.
- **Safe matching**: Glob metacharacters in the typed prefix are escaped before
  appending `*`. Case and arbitrary bytes are preserved, batches are
  deduplicated, empty batches continue until cursor `0` or a budget limit, and
  `KEYS` is never used.
- **Result handling**: `0` matches leaves input unchanged; `1` match on a
  complete scan inserts immediately; multiple matches open a popup. Partial
  scans report **at least N matches (partial scan)** and prompt for `y` (show),
  `c` (continue another page), or `Enter`/`Esc`/`n` (cancel)—a partial single
  match is never treated as unique. Editing or `Esc` cancels in-flight work.

| Discovery limit | Default | CLI option |
| --- | --- | --- |
| Display confirmation threshold | 100 keys | `--completion-threshold` |
| Retained distinct keys | 10,000 | `--scan-max-keys` |
| Retained raw key bytes | 4 MiB | `--scan-max-bytes` |
| `SCAN` batches per step | 32 | `--scan-max-batches` |
| Time budget per step | 750 ms | `--scan-ms` |
| Auxiliary socket timeout | 1,000 ms | `--timeout-ms` |

Limits are checked between requests (an in-flight request can add up to its
socket timeout). `COUNT` is a Redis work hint, not a hard cap.

**Redis `CONFIG` parameter completion:** Pressing `Tab` in `CONFIG GET` or any
parameter-name position of `CONFIG SET` runs a single background `CONFIG GET`
lookup and offers matching names. Plain prefixes append `*` automatically;
explicit globs such as `slowlog-*` or `*max-len` are sent as typed. Lists
larger than `--completion-threshold` ask before displaying, and missing ACL
permission never prevents manual entry.

### Live reply-size hints

While typing with the cursor at the end of the line, supported read commands
display an accented size hint after the argument hint:

```text
default@127.0.0.1:6379 ❯ SMEMBERS set1 [3 members]
default@127.0.0.1:6379 ❯ SUNION set1 set2 [key ...] [≤5 members]
```

- **Probed commands**: Single-key `SMEMBERS`, `HGETALL`, `HKEYS`, `HVALS`,
  `LRANGE`, and `GET` (bytes via `STRLEN`), plus multi-key upper bounds (`≤`)
  for unions (`SUNION`, `ZUNION`), intersections (`SINTER`, `ZINTER`), and
  differences (`SDIFF`, `ZDIFF`). Only `access`-flagged key specs count, so
  destination keys (e.g. `SUNIONSTORE dest ...`) are skipped.
- **`KEYS` preview**: `KEYS *` uses a single `DBSIZE` (`[~500 keys]`). Other
  patterns run a background `SCAN MATCH`, showing running
  `[~0/500 keys; scanning]` counts against the initial `DBSIZE` snapshot until
  cursor `0` (`[~42/500 keys]`). The `~` remains because [`SCAN`][scan] can
  return duplicates and keys may change concurrently. `KEYS` itself is never
  executed for hints.
- **Auto-refresh**: While the line stays unchanged at end-of-line, cheap count
  probes (`SCARD`, `HLEN`, `LLEN`, `STRLEN`, `ZCARD`, `DBSIZE`) refresh every
  500 ms (`size-hint-refresh-ms`), and `KEYS <pattern>` scan passes refresh
  every 5,000 ms (`scan-hint-refresh-ms`). Each interval starts after the
  previous probe finishes so probes never overlap, and refreshes replace the
  hint only when final. Set either to `0` or less to probe once per edit.
- **Configuration**: Disable all probes with `size-hints = false` or only
  `KEYS` probes with `[keys-hints] enabled = false`. Tune `[keys-hints].count`
  (default `1000`), global `tick-ms` (default `100`), optional
  `[keys-hints].tick-ms`, and `size-hint-threshold` (default `10000`, switches
  from `theme.size-hint` to `theme.size-hint-warning`). Hints are purely
  informational and separate from `--reply-threshold` confirmation.

### Safe reads and the action prefix

Interactive safe mode substitutes streaming scans or bounded rank pages for
potentially huge reads without retaining the entire reply in memory:

| Command | Small read (≤ threshold) | Large read (> threshold) |
| --- | --- | --- |
| `KEYS pattern` | Always scan | `SCAN MATCH pattern` |
| `SMEMBERS key` | Native reply after `SCARD` | `SSCAN` |
| `HGETALL key` | Native reply after `HLEN` | `HSCAN` (keeps field/value pairs together) |
| `HKEYS key` / `HVALS key` | Native reply after `HLEN` | `HSCAN` (projects fields / values) |
| `LRANGE key start stop` | Native reply | Ordered `LRANGE` pages |
| Rank `ZRANGE` / `ZREVRANGE` | Native reply | Ordered rank pages (`REV`/`WITHSCORES` preserved) |

Configure thresholds independently of completion and live hints (or via
`rmycli config set safe-reads.threshold ...`):

```toml
[safe-reads]
threshold = 10000  # Native replies at/below this count; 0 scans/pages all nonempty reads.
batch-size = 128   # Items per rank page, or SCAN-family COUNT hint.
```

- **Planning**: Provably short ranges near an end (`LRANGE list 0 4`, tail
  slices) skip `LLEN`/`ZCARD`. Negative bounds and inclusive stops are resolved
  against the initial length for paging. Failed probes report an error and
  never silently fall back to an unbounded read.
- **Streaming & cancellation**: Large reads stream individual items or pairs
  (JSON/CSV formats per item/pair). `Ctrl-C` stops after the in-flight request,
  discards buffered output, labels the result partial, and keeps the
  connection. Scans/pages are not snapshots and scans may emit duplicates or
  empty batches; paging stops at the initial end or a short page.
- **Scope**: Other commands and non-rank forms (`BYSCORE`, `BYLEX`, `LIMIT`)
  execute unchanged. Safe reads apply only in interactive mode and are
  unavailable during `MULTI`, `WATCH`, or streaming sessions.

> [!WARNING]
> **Lists have no scan cursor.** Paging `LRANGE` bounds each reply and lets
> `Ctrl-C` stop between pages, but Redis still traverses to each offset. Deep
> list offsets can block even on small replies, and paging a large list
> increases total server work. `rmycli` prints a notice for paged or deep list
> reads. See [Redis's `LRANGE` documentation][lrange].

#### Action prefix (`Ctrl+X`) and `Ctrl+Enter`

Release `Ctrl+X`, then press an action key (`{ctrl}` displays `[Prefix]` while
waiting):

- **`s`**: Toggle one-command safe mode (`[safe]`). Survives editing,
  completion, history search, server selection, and invalid/local commands;
  clears once a Redis command is dispatched.
- **`S`**: Toggle persistent safe mode (italic `[safe]`) for the session until
  toggled off.
- **`c`** (configurable via `navigation.shortcut`): Open server selection.

Any other key, a second `Ctrl+X`, paste, or focus change cancels a pending
prefix and runs the key's normal action (so `Ctrl+X, Enter` submits normally).
The prefix uses ordinary control bytes and works through `tmux` without extra
configuration. To rebind it, set `alternate-prefix = "ctrl+g"` (case-insensitive
`Ctrl+<letter>`; `A, C, D, E, H, I, J, K, L, M, R, U` are reserved).

`Ctrl+Enter` requests safe execution for the current command on terminals that
distinguish it from `Enter`. `rmycli` requests the
[Kitty keyboard protocol][keyboard-protocol] for modifier press/release events,
displaying `[Ctrl]` in `{ctrl}` while Ctrl is held when safe mode and prefix
are off. If your terminal or multiplexer sends plain `Enter` for `Ctrl+Enter`,
use `Ctrl+X, s` instead (see [tmux modifier-key troubleshooting][tmux-modifiers]).

### Switching servers and MIGRATE completion

Press `Ctrl+X, c` (or type `\connect` / `\c`) to switch endpoints without
exiting:

```text
\connect qa                         # Named instance from rmycli.toml
\connect redis.example.com 6380     # Host and port
\connect redis.example.com:6380
\connect [::1]:6379
\connect rediss://redis.example.com:6380
\connect -                          # Previous successful connection
\connect --cluster                  # Restrict completion and target to cluster peers
\connect --all                      # Sort all targets alphabetically
```

- **Candidate priority**: Reachable-looking cluster peers (from background
  `CLUSTER NODES`, excluding failed/handshaking/disconnected/addressless nodes),
  then configured instances, saved credential endpoints (without unlocking
  encrypted stores), and up to 100 endpoints visited in this session.
- **Draft & socket safety**: `Ctrl+X, c` preserves your draft across `Esc`,
  `Ctrl-C`, and submission. The new connection opens and authenticates before
  replacing the old one, so failures or `Ctrl-C` retain the current socket.
  Switching is blocked during `MULTI`, `WATCH`, subscriptions, or streaming.
  Successful switches reload metadata, update the prompt, and swap per-server
  history.
- **Settings inheritance**: Named instances use their configured DB, protocol,
  TLS, and credentials (and take precedence over cluster inheritance). Unrelated
  endpoints start at DB 0 with global `resp` and look up saved credentials for
  that endpoint (`rediss://` uses system trust; URLs with credentials or `/db`
  are rejected here). Verified cluster peers inherit protocol, TLS, and—unless
  `reuse-cluster-auth = false`—current credentials.

```toml
[navigation]
shortcut = "c"             # Lowercase letter after prefix; 's' is reserved
prefer-cluster = true      # false sorts all candidates alphabetically
discover-cluster = true    # false disables CLUSTER NODES lookups
reuse-cluster-auth = true  # Only verified peers inherit current credentials
migrate-timeout-ms = 5000  # Advisory timeout suggestion for MIGRATE
```

**[`MIGRATE`][migrate] destination completion:** Pressing `Tab` suggests actual
destination **hosts** (never instance aliases), matching **ports**, database
`0` plus matching configured instance databases, and `migrate-timeout-ms`.
Passwords are never suggested or copied into commands; key positions and
options (`COPY`, `REPLACE`, `AUTH2`, `KEYS`) continue using standard metadata
and key completion.

### Command history and Ctrl-R search

- **Storage**: Stored as JSON lines in `$XDG_CONFIG_HOME/rmycli_history`
  (normally `~/.config/rmycli_history`), capped at **500 entries total across
  all servers**. Written atomically with owner-only permissions on Unix (follows
  symlinks, merges overlapping sessions on exit or server switch, warns on
  stale `rmycli_history.lock`). Independent of `--config` and `--no-config`.
- **Per-server filtering**: Up/Down and `Ctrl-R` filter to the current endpoint
  by default (databases and accounts share history). Set
  `history-per-server = false` to search all endpoints together while retaining
  server tags.
- **Sensitive exclusions**: `AUTH`, `HELLO`, `ACL SETUSER`, `CONFIG SET`,
  `MIGRATE` with `AUTH`/`AUTH2`, and credential-bearing Redis URLs are excluded
  from disk history, in-memory recall, and submitted-command echoes.
- **Search syntax**: `Ctrl-R` opens a popup seeded with your current line.
  Space-separated terms must all match in any order; results stay newest-first
  and deduplicated. Plain terms match fuzzily (`gusr` matches `GET user:42`),
  while a leading apostrophe matches an exact substring (`'user`,
  [fzf][fzf-syntax] style; escape spaces as `'GET\ user`). Lowercase terms are
  case-insensitive; any uppercase letter makes a term case-sensitive. `Enter`
  recalls for editing without executing; `Esc`/`Ctrl-C` restores the original
  draft and cursor. Works in `tmux` using standard control bytes.

---

## CLI, scripting, and redis-cli options

Options precede the Redis command; once the command starts, all remaining
arguments pass through unchanged (including `-1` or `--raw`). Naming and core
semantics follow the [`redis-cli` reference][redis-cli].

| Category | Supported options |
| --- | --- |
| Connection | `-h`, `-p`, `-s`, `-u`, `-n`, `-t`, `--timeout-ms` |
| Authentication | `-a`, `--pass` (`--password`), `--user`, `--askpass`, `--no-auth-warning` |
| Protocol & session | `-2`, `-3`, `--name`, `-c`, `--show-pushes yes\|no` |
| TLS | `--tls`, `--cacert`, `--cacertdir`, `--cert`, `--key`, `--insecure` |
| Output | `--raw`, `--no-raw`, `--csv`, `--json`, `--quoted-json`, `-d`, `-D` |
| Scripting | `-x`, `-X`, `--quoted-input`, `-r`, `-i`, `--eval`, `-e` |
| Key listing | `--scan`, `--pattern`, `--quoted-pattern`, `--count` |
| Local & info | `--config`, `--no-config`, `--instance`, `--set-default-user`, `--help`, `-v`/`--version`, `--verbose` |

```sh
rmycli -3 --name maintenance -h localhost -p 6379
rmycli --askpass --user alice
rmycli --tls --cacert ca.pem --cert client.pem --key client.key
rmycli --json HGETALL account:1
rmycli -r 5 -i 0.5 INCR counter
printf 'hello\n' | rmycli -x SET greeting
rmycli -D '' --raw DUMP key > key.dump
rmycli -X payload RESTORE key2 0 payload REPLACE < key.dump
rmycli --quoted-input GET '"key\x00with-nul"'
rmycli --eval script.lua key1 key2 , arg1 arg2
rmycli --scan --pattern 'user:*' --count 100
```

### Option details

- **Protocol (`-2` / `-3`)**: RESP2 is the default unless configured via
  `resp = 3` globally or per instance. `-2`/`-3` override config (combining
  both is rejected); `--json` and `--quoted-json` select RESP3 unless `-2` is
  passed. Auxiliary connections always use RESP2 independently.
- **Authentication**: Precedence is `--askpass` > `-a`/`--pass` >
  `REDISCLI_AUTH` > instance/URL/saved credentials. `--askpass` disables echo,
  requires terminal stdin, and conflicts with `-x`/`-X`. Command-line
  credentials emit a warning unless `--no-auth-warning` is passed.
- **Timeouts (`-t` / `--timeout-ms`)**: `-t` sets the connection timeout in
  seconds (decimals allowed; `-t 0` uses the OS timeout). Default is
  `--timeout-ms` (1,000 ms). Auxiliary connections stay bounded by
  `--timeout-ms` even with `-t 0`. Intentionally blocking commands have no read
  timeout.
- **Binary stdin, quoting, repetition, Lua**: `-x` appends all stdin bytes as
  the last argument; `-X TAG` replaces the first matching non-command argument.
  `--quoted-input` decodes each argument with `\xHH` escapes. `-r N` repeats
  (`0` runs nothing, `-1` repeats until `Ctrl-C`) with `-i SECONDS` delay.
  `--eval FILE` sends `EVAL`, separating keys and args at a standalone `,`
  (without `,`, all trailing args are keys).
- **Output formats & RESP3 pushes**: `-d` separates raw array elements and `-D`
  separates raw replies (empty allowed). JSON preserves valid UTF-8, escapes
  invalid UTF-8 bytes, quotes nonfinite doubles, and wraps nested errors as
  objects (`--quoted-json` keeps all byte escapes ASCII). CSV uses `redis-cli`
  escaping. `--show-pushes` defaults to on for terminal stdout; in the live
  editor, idle invalidations render immediately in bold as
  `-> invalidate: 'key'` (or `(nil)`) without disturbing input, and hidden
  pushes are still drained while Pub/Sub messages remain visible.
- **Streaming `--scan`**: Streams batches until cursor `0` without retaining
  the keyspace (`Ctrl-C` stops early, `-i` throttles, `--count` is a hint).
  Like `redis-cli`, results are not deduplicated or snapshot-consistent.
- **Cluster & Valkey redirects**: Cluster mode is auto-detected via
  `INFO SERVER` (disable with `auto-cluster = false`; `-c` forces `MOVED`/`ASK`
  following and conflicts with `-s`). Valkey connections automatically
  advertise `CLIENT CAPA REDIRECT` for standalone primary failover (`REDIRECT
  host:port`), independently of `auto-cluster` and `-c` (use `READONLY` to read
  from a replica; see [CLIENT CAPA][client-capa]). Redirect following is
  bounded to 5 hops, preserves TLS/auth/DB/protocol/client name, skips
  `MULTI`/`WATCH`/streaming and Unix sockets, and never retries network errors.

### Omitted and unsupported options

- **Admin/diagnostic modes**: Use `redis-cli` for `--cluster`, `--replica`/
  `--slave`, `--rdb`, `--functions-rdb`, `--pipe`/`--pipe-timeout`, `--stat`,
  `--latency*`, `--intrinsic-latency`, `--lru-test`, `--vset-recall*`,
  `--bigkeys`, `--memkeys*`, `--keystats*`, `--hotkeys`, and `--ldb*`.
- **Transport knobs**: `-4`/`-6`, `--sni`, `--tls-ciphers`, and
  `--tls-ciphersuites` are unsupported (TLS uses the hostname for SNI and
  rustls defaults). Unsupported switches fail explicitly rather than acting as
  no-ops.

---

## Shell completions

Dynamic completions cover CLI flags, fixed values, file paths, configured
`--instance` names, and locally saved usernames for `--user` and
`--set-default-user`. Add the line for your shell to its startup file:

```bash
# Bash (~/.bashrc)
source <(COMPLETE=bash rmycli)
```

```zsh
# Zsh (~/.zshrc, after compinit)
autoload -Uz compinit; compinit
source <(COMPLETE=zsh rmycli)
```

```fish
# Fish (~/.config/fish/completions/rmycli.fish)
COMPLETE=fish rmycli | source
```

```powershell
# PowerShell ($PROFILE)
$env:COMPLETE = 'powershell'
rmycli | Out-String | Invoke-Expression
Remove-Item Env:\COMPLETE
```

```elvish
# Elvish (rc.elv)
eval (E:COMPLETE=elvish rmycli | slurp)
```

Powered by [`clap_complete`'s dynamic engine][clap-complete]. Example:

```text
rmycli -p 7000 --user <Tab>     # alice, mike
rmycli -p 7000 --user m<Tab>    # mike
```

Completions are **strictly offline**: they never connect to Redis, prompt for a
passphrase, unlock encrypted stores, or modify files. Endpoint matching follows
`-h`/`-p`, `-u`/`REDIS_URL`, `-s`, `--tls`, and `--instance` (`localhost` and
`127.0.0.1` are distinct). Encrypted stores omit username suggestions even if a
legacy plaintext file exists; `--no-config` disables local suggestions;
missing/invalid files and names with control characters are quietly skipped.

---

## Configuration

Settings load once at startup from the first existing file (files are not
merged):

1. `$XDG_CONFIG_HOME/rmycli.toml` (defaults to `~/.config/rmycli.toml` if
   unset, empty, or relative)
2. `rmycli.toml` in each directory in `$XDG_CONFIG_DIRS` (default `/etc/xdg`)

Use `--config PATH` to select a file explicitly or `--no-config` for built-in
defaults (also disables saved auth). Malformed TOML, unknown keys, or invalid
values fail before connecting. `--help` and `--version` never read config.

See [rmycli.dist.toml](rmycli.dist.toml) for a fully commented reference of
every setting and default. Example `~/.config/rmycli.toml`:

```toml
resp = 3
size-hints = true
size-hint-threshold = 10000
tick-ms = 100
size-hint-refresh-ms = 500   # Cheap counts; <= 0 disables refresh.
scan-hint-refresh-ms = 5000  # KEYS SCAN passes; <= 0 disables refresh.

[keys-hints]
enabled = true
count = 1000
# tick-ms = 50               # Optional override of global tick-ms.

[theme]
inline-hint = "dark_grey"
size-hint = "dark_cyan"
size-hint-warning = "red"

[theme.commands]
GET = "cyan"
LRANGE = "#89b4fa"
XGROUP = "green"
"XGROUP CREATE" = "yellow"

[instances.qa]
host = "redis.qa.example.com"
port = 6379
db = 0
user = "alice"
password-env = "QA_REDIS_PASSWORD"
tls = false
resp = 2                     # Overrides top-level resp for this instance.
```

> [!NOTE]
> Top-level settings (`resp`, `auto-cluster`, `history-per-server`, `prompt`,
> `alternate-prefix`, `save-auth`, `encrypt-auth`, `size-hints`, `tick-ms`,
> refresh intervals) must appear **before any `[table]` heading** in TOML.

### Managing settings with `rmycli config`

Read, validate, and edit `rmycli.toml` offline while preserving comments and
formatting:

```sh
rmycli config get theme.inline-hint
rmycli config set theme.inline-hint cyan
rmycli config set theme.commands.LRANGE '#89b4fa'
rmycli config set 'theme.commands."XGROUP CREATE"' yellow
rmycli config unset theme.commands.LRANGE
rmycli config set resp 3
rmycli config set instances.qa.host redis.qa.example.com
rmycli config set instances.qa.password-env QA_REDIS_PASSWORD
rmycli config get theme.inline-hint --color always
```

- Lowercase `rmycli config` runs local operations; uppercase `rmycli CONFIG ...`
  runs the Redis command. Interactive `CONFIG` commands are unaffected.
- `get` prints effective values (defaults and inheritance) without resolving
  password env vars. `set` validates the full resulting file before atomic
  replacement and redacts password updates as `[redacted]`. `unset` removes an
  explicit setting.
- Color settings show a live `sample text` preview on terminals (respecting
  `NO_COLOR`; override with `--color always|never`).
- Dotted keys follow TOML syntax (quote segments with dots or spaces). Edits
  write to `$XDG_CONFIG_HOME/rmycli.toml` (copying a system file first if only
  a system config exists; symlinks and permissions are preserved, new files are
  owner-only on Unix). `--config PATH` works before or after `config`.

### Named instances and protocol defaults

Select a saved instance with `rmycli --instance qa` (or
`rmycli --instance qa PING`). Instance names are case-sensitive and opt-in.

- All instance fields are optional (`127.0.0.1:6379`, `db = 0`, `tls = false`,
  `resp` inherited from top-level `resp` which defaults to `2`).
- Use `password` or `password-env` (never both). Explicit `-h`, `-p`, `-n`,
  `--user`, `-a`/`--pass`, `REDISCLI_AUTH`, and `--tls` override instance
  settings. `--instance` conflicts with `-u`/`REDIS_URL` and `-s`.

### Prompt customization

Default prompt: cyan `user@address[db]` and a green Unicode `❯`
(`alice@localhost:6379[2] ❯ `). Customize with top-level `prompt` or
`rmycli config set prompt ...` (restart open shells to apply):

| Placeholder | Value |
| --- | --- |
| `{user}` | Session username, or `default` |
| `{address}` | `host:port` or Unix socket path |
| `{host}`, `{port}` | Host and port separately (Unix: path and empty port) |
| `{db}` | Current database number, including `0` |
| `{database}` | `[N]` for nonzero DB, otherwise empty |
| `{transport}` | `redis`, `rediss`, or `unix` |
| `{ctrl}` | `[Prefix]`, `[safe]` (italic when persistent), or `[Ctrl]` while Ctrl is held |
| `{color:<spec>}` | Foreground color for following text |
| `{reset}` | Reset foreground color to terminal default |

Use `{{` and `}}` for literal braces. `NO_COLOR` suppresses colors when
nonempty. Unknown placeholders, invalid colors, unmatched braces, and control
characters/newlines fail validation before connecting. Plain ASCII recipe:

```toml
prompt = "{user}@{address}{database}{ctrl}> "
```

See [rmycli.dist.toml](rmycli.dist.toml) for more copyable prompt recipes.

### Hint colors and theming

`[theme]` controls foreground colors for inline argument hints
(`inline-hint`, default `dark_grey`) and reply-size hints (`size-hint`, default
`dark_cyan`; `size-hint-warning`, default `red` at/above
`size-hint-threshold`). `[theme.commands]` overrides argument hints per command
or subcommand (case-insensitive, whitespace-normalized; subcommand > parent >
`inline-hint`; unknown module commands allowed; duplicates rejected).

Supported color values (shared by `[theme]` and `prompt`):

- **Named**: `black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`,
  `white`, `grey`, `dark_grey`, `dark_red`, `dark_green`, `dark_yellow`,
  `dark_blue`, `dark_magenta`, `dark_cyan`, `reset`
- **RGB hex**: `"#RRGGBB"` (quote in TOML so `#` is not parsed as a comment)
- **RGB / palette**: `"rgb_(R,G,B)"`, `"ansi_(N)"` (values `0`–`255`)

---

## Saved authentication

If a server requires authentication, the interactive shell notifies you and
uses bundled metadata until you run `AUTH` or `HELLO 3 AUTH ...`, after which
it reloads `COMMAND`/`COMMAND DOCS` and updates background connections (waiting
for `MULTI`/`WATCH` to end).

### Plaintext credential store

Saved credentials live separately in `$XDG_CONFIG_HOME/rmycli-auth.toml`
(normally `~/.config/rmycli-auth.toml`), even when `--config` selects another
main config file. `--no-config` disables both reading and writing credentials.

```toml
[servers."redis://127.0.0.1:7000"]
# Omit user for password-only authentication.
user = "default"
password = "replace-me"

[servers."rediss://redis.example.com:6379"]
default-user = "alice" # Optional; must name a saved account.

[servers."rediss://redis.example.com:6379".users]
alice = "alice-password"
bob = "bob-password"

# IPv6 and Unix socket keys:
# [servers."redis://[::1]:6379"]
# [servers."unix:/absolute/path/to/redis.sock"]
```

- **Matching**: Exact match on transport, lowercase host (no trailing dot), and
  port (or socket path); databases share credentials.
- **Account selection**: Explicit `--user`/URL/instance user matches that
  account only (no fallback). Otherwise, `default-user` wins, or the first
  saved account alphabetically. Set the default offline with
  `rmycli -h host --set-default-user alice` (use `default` for a password-only
  entry). Explicit CLI, env, URL, instance, and `--askpass` passwords always
  take precedence.
- **Automatic saving** is **off by default**. Enable it with top-level
  `save-auth` (`false`, `"local"`, or `"always"`—or
  `rmycli config set save-auth local`). `"local"` matches `localhost`,
  IPv4/IPv6 loopback, and Unix sockets (no DNS or RFC 1918 matching). Saves run
  only after successful auth, including redirected destinations.
- **File safety**: Automatic writes are atomic with mode `0600` on Unix, follow
  symlinks, and coordinate via a `.toml.lock` file. Manually created files
  should be `chmod 600`. Invalid files are never echoed or overwritten. Binary
  non-UTF-8 credentials execute normally but are not saved or reused on
  auxiliary connections.

### Encrypted credential store

Move existing plaintext credentials into an encrypted store at
`$XDG_CONFIG_HOME/rmycli/auth.enc`:

```sh
rmycli auth encrypt   # Merge plaintext into encrypted store, verify, set encrypt-auth = true
rmycli auth decrypt   # Confirm and merge encrypted accounts back into plaintext, remove auth.enc
rmycli auth passwd    # Rotate master passphrase offline
```

In the interactive shell, run `\auth lock`, `\auth unlock`, or `\auth passwd`.
Locking clears the cached key and credentials from the shared store (active
Redis connections retain credentials already copied for reconnects/assistance
until exit).

- To encrypt from the first save, set top-level `encrypt-auth = true` alongside
  `save-auth = "local"` or `"always"`. Toggling `encrypt-auth` alone never
  moves credentials; `rmycli config set` notes when credentials remain in the
  other store.
- An existing `auth.enc` always takes precedence over `rmycli-auth.toml` and
  never falls back to plaintext on error or failed unlock.
- Master passphrases (up to 1,024 UTF-8 bytes) are accepted only from hidden
  terminal prompts (`Esc`/`Ctrl-C` cancels; never CLI args or env vars).
  Passwords inside `[instances]` in `rmycli.toml` are not encrypted; prefer
  `password-env` there.

<details>
<summary>Encrypted file format (Version 1) and security internals</summary>

`rmycli` uses libsodium via [Alkali](https://docs.rs/alkali/0.3.0/):
**Argon2id 1.3** (one lane, initially 64 MiB and 2 passes, random 16-byte salt)
derives a 256-bit key, and **XChaCha20-Poly1305-IETF** (fresh random 24-byte
nonce per write) encrypts the JSON payload with the 60-byte header as
associated data.

Version 1 header layout (unsigned big-endian integers):

| Offset | Bytes | Field |
| --- | --- | --- |
| `0` | 8 | Magic: `RMYAUTH\0` |
| `8` | 2 | Format version (`1`) |
| `10` | 1 | KDF (`1` = libsodium Argon2id 1.3, 1 lane) |
| `11` | 1 | AEAD (`1` = XChaCha20-Poly1305-IETF) |
| `12` | 4 | KDF memory limit (bytes) |
| `16` | 4 | KDF operation limit (passes) |
| `20` | 16 | Random salt |
| `36` | 24 | Random nonce |
| `60` | var | Ciphertext + 16-byte Poly1305 tag |

- **Validation & locking**: Readers reject files > 8 MiB, unknown versions/algs,
  and KDF costs outside 64–256 MiB or 2–6 passes before deriving a key.
  Directory must be owned by you with mode `0700`; files must be regular,
  single-link, owned by you, and mode `0600` (symlinks/hard links rejected).
  Writes fsync the temp file, atomically rename, fsync the directory, serialize
  with a stable `auth.lock` (`flock`), and reject stale snapshots.
- **Memory & caveats**: Passphrases, plaintexts, and cached passwords zeroize
  on drop; keys use libsodium protected memory. Third-party client/serde copies
  and OS crash dumps cannot be fully erased. Losing the master passphrase loses
  stored credentials. Deleting a plaintext file does not securely erase blocks
  from SSDs, CoW filesystems, or backups. Files are portable between supported
  Unix machines when copied into a `0700` directory with mode `0600`.

</details>

---

## Reply-size confirmation and session state

- **Pre-execution `LRANGE` confirmation**: Before ordinary `LRANGE` execution,
  an auxiliary `LLEN` estimates the inclusive element count (handling negative
  indexes). Above `--reply-threshold` (default `10000`), interactive mode asks:

  ```text
  Continue? [y/N] May return about 3000000 elements (not bytes; data can change).
  ```

  Declining keeps the command ready to edit. Noninteractive mode exits with an
  error unless `--yes` (`-y`) is given. Unknown/failed probes permit manual
  execution. Estimates are element counts, not byte or memory caps.
- **Auxiliary connection isolation**: Completion, estimation, and live hints
  run on separate synchronous connections using the tracked database and
  credentials. They automatically pause during `MULTI`, `WATCH`, Pub/Sub, and
  streaming. `SELECT`, `AUTH`, `HELLO`, and `RESET` (including queued
  `SELECT`/`AUTH` at `EXEC`) keep auxiliary settings in sync.
- **Reconnection**: Interactive sessions reconnect quietly after connection
  loss or `Ctrl-C` during execution/MONITOR without replaying interrupted
  commands. Reconnection preserves endpoint, DB, credentials, protocol, and
  client name, starting a fresh session without restoring transactions, watches,
  or subscriptions. `Ctrl-C` closes the socket locally without needing
  `CLIENT KILL`.

---

## Compatibility and limits

- **Redis versions**: Redis 7+ provides the richest `COMMAND`/`COMMAND DOCS`
  metadata. Older servers and ACL-restricted connections fall back cleanly to
  labeled bundled documentation and legacy metadata.
- **Modules & ambiguity**: Module completion of unfinished commands requires
  key specs or argument docs (`COMMAND GETKEYS` needs sufficient arguments and
  ACL access). Ambiguous partial inputs (such as `XREAD STREAMS k`) make
  best-effort advisory suggestions and never block manual submission.
- **Cluster & scans**: Key completion scans only the connected node and DB.
  `-c` / `auto-cluster` follows redirects; slot-map routing and cluster-wide
  key discovery are not implemented. Server navigation reads `CLUSTER NODES`
  without probing each peer.
- **Pub/Sub & `MONITOR`**: Pub/Sub replies stream while the prompt accepts
  further commands (RESP2/RESP3 restrictions enforced by Redis); `Ctrl-C` at
  the subscribed prompt sends `UNSUBSCRIBE` (keeping the connection and any
  pattern/shard subscriptions). `MONITOR` hides the prompt until `Ctrl-C`
  closes and quietly reconnects; terminal controls remain escaped.
- **Reply memory**: Command replies (outside safe-read streaming) are decoded
  in memory before display; `LRANGE` estimation is not a general memory cap.
- **Platform**: Encrypted vault and private file checks target Unix (Linux and
  macOS).

---

## Development

### Architecture

The crate separates byte-preserving parsing (`input`), command metadata & NFA
argument grammar (`metadata`, `grammar`), command-specific hints (`hints`),
bounded scan discovery (`scan`), reply estimation (`estimate`), safe reads
(`safe_read`), server navigation (`navigation`), async session transport &
state (`transport`, `session`), reply formatting (`output`), background workers
(`worker`), interactive terminal UI (`terminal/{mod,editor,render}`),
configuration & auth stores (`config`, `config_cli`, `auth`, `auth_vault`,
`history`, `locked_file`, `secret`, `prompt`), and CLI/batch/completions
(`cli`, `batch`, `shell_completion`).

The session uses raw async TCP/Unix/TLS streams (`tokio`, `tokio-rustls`,
`rustls`, `rustls-native-certs`) with `redis`'s public `combine` async decoder
on a dedicated reader task feeding a bounded 64-message channel, keeping user
commands, streaming replies, and protocol switches serialized on one socket.

### Testing and checks

Install `redis-server` for isolated integration tests (each starts its own
disposable Unix-socket server with persistence disabled; the cluster navigation
fixture binds loopback TCP ports and never touches an existing database).

Run before every commit (including doc-only commits):

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
```

Run the real-PTY terminal smoke suite (requires `redis-cli`, Python 3, and
optionally `tmux` for private tmux history/prefix checks):

```sh
cargo build --locked
python3 tests/terminal_smoke.py
# Or test a specific binary:
RMYCLI_TEST_BINARY=target/x86_64-unknown-linux-musl/release/rmycli \
  python3 tests/terminal_smoke.py
```

Follow the 80-column `rustfmt.toml` style and keep `Cargo.lock` tracked. See
[AGENTS.md](AGENTS.md), [CHANGELOG.md](CHANGELOG.md), and
[data/README.md](data/README.md).

### CI, distribution binaries, and publishing

- [**CI**](.github/workflows/ci.yml) runs `fmt`, `clippy`, and all Rust tests
  on Linux and macOS, plus `tests/terminal_smoke.py` (with `tmux`) on Linux.
- [**Distribution binaries**](.github/workflows/dist.yml) runs on `v*` tags (or
  manually) and uploads checksummed tarballs containing `rmycli`, `README.md`,
  licenses, and `rmycli.dist.toml`:

  | Archive | Contents |
  | --- | --- |
  | `rmycli-x86_64-unknown-linux-musl.tar.gz` | Static Linux x86-64 binary |
  | `rmycli-aarch64-unknown-linux-musl.tar.gz` | Static Linux ARM64 binary |
  | `rmycli-universal-apple-darwin.tar.gz` | macOS 11+ Intel & Apple Silicon (ad-hoc signed) |

  Static Linux builds are verified to have no dynamic interpreter or shared
  library dependencies (TLS still reads system CA certs or `--cacert` at
  runtime). macOS builds verify both architectures with `lipo` and test on
  Apple Silicon.
- **Releasing**: Maintainers can prepare a tagged release commit using
  [`.agents/skills/release-rmycli/SKILL.md`](.agents/skills/release-rmycli/SKILL.md),
  then publish to [crates.io](https://crates.io) after CI and distribution
  checks pass:

  ```sh
  cargo package --list
  cargo publish --dry-run --locked
  cargo publish --locked
  ```

  See the [Cargo publishing guide][publishing] for details.

---

## License

Application source code is licensed under the [MIT License](LICENSE). Bundled
Redis command documentation in `data/commands.json` is separately licensed
under CC BY-SA 4.0; see [data/README.md](data/README.md) and
[data/REDIS-DOC-LICENSE](data/REDIS-DOC-LICENSE).

[clap-complete]: https://docs.rs/clap_complete/latest/clap_complete/env/index.html
[client-capa]: https://valkey.io/commands/client-capa/
[command]: https://redis.io/docs/latest/commands/command/
[command-docs]: https://redis.io/docs/latest/commands/command-docs/
[fzf-syntax]: https://junegunn.github.io/fzf/search-syntax/
[keyboard-protocol]: https://sw.kovidgoyal.net/kitty/keyboard-protocol/
[lrange]: https://redis.io/docs/latest/commands/lrange/
[migrate]: https://redis.io/docs/latest/commands/migrate/
[publishing]: https://doc.rust-lang.org/cargo/reference/publishing.html
[redis-cli]: https://redis.io/docs/latest/develop/tools/cli/
[scan]: https://redis.io/docs/latest/commands/scan/
[tmux-modifiers]: https://github.com/tmux/tmux/wiki/Modifier-Keys
