# Wineglass local diagnostics MCP

Ask your local AI client: **"Why did Wineglass stop on my last launch, and which component should I check?"** The companion reads the same worker logs that Wineglass writes. You don't need Debug logging, a running game, an API key, or a network server. The server does not modify Wineglass, your games, or your saves. Your AI client may send the returned summary to its model provider.

## Connect

Use the project source checkout or an extracted source archive and Python 3.12. From the project root, install the pinned [official MCP Python SDK](https://pypi.org/project/mcp/1.30.0/) in a dedicated environment:

**Windows (PowerShell)**
```powershell
py -3.12 -m venv .venv-wineglass-mcp
.\.venv-wineglass-mcp\Scripts\python.exe -m pip install -r tools/wineglass-mcp/requirements.txt
```

**Linux**
```sh
python3 -m venv .venv-wineglass-mcp
.venv-wineglass-mcp/bin/python -m pip install -r tools/wineglass-mcp/requirements.txt
```

In a client supporting **local stdio MCP servers**, add a server called `wineglass`. Set **command** to that environment's **absolute Python executable path** and **arguments** to `-B` followed by the **absolute path** to `tools/wineglass-mcp/server.py`. Use a separate argument for each value; spaces in paths are fine. No port or URL is needed.

For example, from the project root in Windows PowerShell, if you use the [Codex CLI](https://developers.openai.com/codex/mcp/):

```powershell
codex mcp add wineglass -- (Resolve-Path .\.venv-wineglass-mcp\Scripts\python.exe).Path -B (Resolve-Path .\tools\wineglass-mcp\server.py).Path
```

For clients that accept JSON, this is a Linux example (replace both paths):

```json
{
  "mcpServers": {
    "wineglass": {
      "command": "/absolute/path/to/iComputer/.venv-wineglass-mcp/bin/python",
      "args": ["-B", "/absolute/path/to/iComputer/tools/wineglass-mcp/server.py"]
    }
  }
}
```

Refresh the client and list tools. You should see `latest_launch` and `recent_failures`. A web-only client that cannot spawn a local stdio process cannot connect this way.

## What your AI sees

- `latest_launch()`: the newest readable launch's recorded build, platform, timestamp, worker exit code or signal, and any recognized failure category.
- `recent_failures(limit=3)`: up to five recorded failures from the newest 24 matching filenames. Incomplete runs aren't counted as confirmed failures.
- A matched symptom carries a **static** source component and suggested test (for example `cargo test --locked -p wineglass-runtime`). This is a lead, not a diagnosis. The default tools do not execute commands.

The tools return no log lines, IPA names, usernames, URLs, game state, guest addresses, or absolute paths. `clean_exit` means the worker returned zero, not that every feature worked; `no_exit_record` means no complete final worker footer was recorded, which can include a still-running app. Unrecognized evidence stays unclassified.

Wineglass normally writes logs in `%LOCALAPPDATA%\Wineglass\Wineglass\data\logs` on Windows, and `$XDG_DATA_HOME/wineglass/logs` (default `~/.local/share/wineglass/logs`) on Linux. If your client does not inherit a custom XDG directory, pass `--log-dir` and its **absolute logs directory** as server startup arguments. A tool call cannot select a path. Only launcher-created filename patterns are eligible. The parser reads the header and at most 64 KiB from the end of each log, skips non-regular files and file links, and declines to scan directories over 4,096 entries. A missing log folder is normal before the first launch.

## Troubleshoot a crash

Select the MCP prompt `diagnose_wineglass_crash` in a client that supports prompts. It gives your AI a repeatable workflow for matching the failing run, choosing a focused regression, and testing a shared translation-layer fix. Opening the prompt does not read logs, run a test, or edit the app. If your client only supports MCP tools, use the same [troubleshooting skill](skills/diagnose-wineglass-crash/SKILL.md) directly.

## Optional offline playtest

Want your AI to test the runtime rather than just read diagnostics? Append `--smoke-runtime` and the absolute path of a **trusted local Wineglass CLI executable** to the server's startup arguments, then reconnect. This adds `list_playtests` and `run_playtest`. Ask: **"Run the built-in Wineglass smoke test and compare the result with my latest launch."**

The only registered test, `hello-headless`, runs the project's checked-in fixture and checks for its expected output. It does not open a window or install or launch any IPA. It uses a temporary data directory, a fixed command, a fixture checksum, and a 15-second timeout; only the result is returned. Keep the project's `fixtures/hello.macho` alongside the source tree. No playtest tool is registered without the opt-in flag. Passing the test verifies the basic guest execution path, **not** a specific game's behavior.

## Check the connection

From the project root, use the venv Python to run (replace `python` below with its path):

```sh
python -B -m unittest discover -s tools/wineglass-mcp -v
```

This checks synthetic Windows/Linux log cases and starts a real MCP client and server over stdio. It does not inspect your own logs. To include a real first-party fixture run through MCP, set `WINEGLASS_TEST_RUNTIME` to the absolute path of your trusted local Wineglass CLI in the test shell.

## Add a diagnostic check

Extend the checked-in category mapping in `diagnostics.py`: match a stable runtime marker and return only a fixed category, source component, and test suggestion. Add a synthetic fixture with private-looking text and verify that none appears in the response. For a new tool, give it a narrow typed interface, register it explicitly in `server.py` or the opt-in playtest module, and test it through stdio. There is no plugin auto-discovery, command-string execution, or self-modifying server.
