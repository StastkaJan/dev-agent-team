# CLI

## Responsibility
`dat` is the binary: `dat serve` plus commands. Every command other than `serve`, machine-side
commands and local diagnostics is a client of `api`, the same one the app and phone use: reads
call `api`, decisions insert a `requests` row through it. The CLI never opens `state.db`.
Secrets enter by stdin or file, never argv. Every command takes `--json`.

## Commands
Names follow `main` where the command exists there. Each lands with its part's milestone.

| Command | `api` | Milestone |
|---|---|---|
| `serve` | — (runs it) | M1 |
| `status [run]`, `inbox`, `runs` | reads | M1 |
| `start <ticket\|pr\|--brief> [--route quick\|standard\|full]`, `stop`, `retry`, `move --on <machine>`, `answer <item> <action> [text]` | requests | M1 |
| `tickets`, `ticket <key>`, `review-requests` | credentialed reads | M2 |
| `review <pr>` | request (`start`, review track) | M2 |
| `connections ls\|add\|test\|rm` | requests | M2 |
| `creds ls\|add\|replace\|rm\|refresh` | requests (secret by stdin) | M1 |
| `doctor` | local diagnostics + `connection_test` | M2 |
| `mcp add\|tools\|allow\|login\|rm` | requests | M2 |
| `package new\|check\|install\|ls`, `run <role> --input <file>` | local (no state) | M1 |
| `settings get\|set` | requests | M3 |
| `chat` | requests | M5 |
| `machine ls\|add --pair <code>\|drain\|rm\|update-endpoints` | requests | M4 |
| `stack gate\|ls\|down\|images` | local diagnostics on this machine | M4 |
| `worker setup --local\|pair\|connector\|controllers\|update` | machine side (run on the compute unit) | M4 |
| `org …` | team server client | M6 |
| `eval <package@version>` | local | M1 |

`worker …` keeps `main`'s name because it runs on the machine being set up; `machine …` is the
member's side. Exit codes: 0 ok, 1 error, 2 refused by serve (the reason is printed).

## Port from `main`
`crates/dat/src/main.rs` (argument parsing only), `crates/api/src/cli.rs`.
