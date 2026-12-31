# rustata-kernel

A prototype Jupyter kernel for [Rustata](https://github.com/AIEconomist/rustata) that lets **Quarto**, **Positron**, and other Jupyter clients run Stata-syntax chunks without a Stata license.

## Architecture

- Each Jupyter kernel instance spawns a local `rustata-cli --json serve` subprocess bound strictly to `127.0.0.1:0` (loopback only, OS-assigned free port).
- Authentication uses a per-session 32-byte random bearer token written to a `0600` temporary file passed via `--token-file` (never exposed on the command line).
- `RUSTATA_TELEMETRY=0` is set by default in both the installed `kernel.json` and the subprocess environment.
- Each cell is sent as a JSON-RPC 2.0 `session.eval` request to `POST /api/rpc` with `Authorization: Bearer <token>`.
- State (dataset in memory, macros, stored estimates) persists across cells for the life of the kernel.
- Text output is sent to Jupyter `stdout`.
- Graphs returned in `plots_added` are fetched via `plots.get` and emitted as `image/svg+xml` `display_data`.
- Non-zero Stata return codes are reported as Jupyter `error` messages with `r(<code>)`.
- Interrupts (`SIGINT`) trigger an out-of-band `session.cancel` RPC call; restarts and shutdowns terminate the `rustata-cli serve` subprocess cleanly.

## Setup on Linux

Clone the `jupyter-kernel` branch and build `rustata-cli` (one command per line):

```bash
git clone -b jupyter-kernel https://github.com/harlananelson/rustata.git
cd rustata
cargo build --release --locked -p rustata-cli
```

Install the Python kernel package and register the `rustata` kernelspec:

```bash
cd jupyter/rustata-kernel
pip install -e .
python -m rustata_kernel.install --user --rustata-cli ../../target/release/rustata-cli
```

If `rustata-cli` is already on your `PATH`, you can omit `--rustata-cli` or set `RUSTATA_CLI=/path/to/rustata-cli`.

## Usage in Quarto

Set `jupyter: rustata` in your document YAML front matter and write ```{stata}``` chunks:

```markdown
---
title: "My Stata Analysis"
format: html
jupyter: rustata
---

```{stata}
set obs 50
gen x = rnormal()
summarize x
```
```

Render the included synthetic-data demo:

```bash
quarto render examples/demo.qmd
```

## Usage in Positron

After registering the `rustata` kernelspec, Positron's Jupyter notebook kernel picker can select **Rustata (Stata syntax)** for `.ipynb` notebooks and Quarto documents using `jupyter: rustata`.

## Running Tests

```bash
python tests/test_kernel.py
```

## Known Limitations

- **Rustata beta coverage**: Rustata is an early beta; some Stata commands, options, or community `.ado` packages are not yet supported or may differ from Stata. Always verify critical results against Stata.
- **No interactive `stdin`**: Interactive prompts inside Stata code are not supported.
- **No tab completion or variable explorer yet**: `do_complete` and Positron's native Variables pane integration are not implemented in this prototype.
- **Workspace confinement**: `rustata-cli serve` confines file access to `--workspace-root` (the kernel's starting working directory) and disables `shell`/`!` and live network `ssc`/`net` downloads by default.
- **Output buffering**: Output is emitted when `session.eval` completes rather than streamed line-by-line over WebSocket.

## License

MIT — see `LICENSE` in this directory.
