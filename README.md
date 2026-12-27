# NeuroTrack

A private view of how you work and how it affects your mind. It runs on your own Windows computer,
keeps everything in one local file, and compares you only with your own usual.

**It gives hints, not a diagnosis.** It never names a condition. If you are struggling, talk to someone
you trust or a doctor.

## What it shows

- **Six weak-point areas:** attention, mental tiredness, stress, low energy and mood, sleep and body clock, recovery.
  Each lists the signals behind it and the [medical research](docs/RESEARCH.md) it comes from.
- **Your day:** work laps, breaks, peak hour, apps, and what you use side by side.
- **Several things at once:** every visible window on every screen and every app making sound, not only the one in front.
- **Your week:** what changed, one thing to try, and what happened after last week's suggestion.
- **Your patterns:** most frequent weak point, busiest, steadiest and slowest hours, and which signals really follow your own check-ins.

Readings start after 3 days, once it knows your usual. Day facts work at once. There is no dashboard yet;
use the terminal, the local API or MCP.

## Example

Part of `neurotrack day`, with made-up data:

```text
2026-12-25   8h 38m active, 0m watching
First use 08:57, last use 23:57, 1 breaks, 1617 app switches
Several things at once: 52% of the time   Steadiness: 8 of 100

Weak points   (50 is your usual, higher is more pressure)
  Attention              100  ████████████████████ much more pressure than usual
  Mental tiredness        92  ██████████████████   much more pressure than usual
  Stress                  86  █████████████████    much more pressure than usual
  Low energy and mood     78  ████████████████     much more pressure than usual
  Sleep and body clock    69  ██████████████       more pressure than usual
  Recovery                82  ████████████████     much more pressure than usual
  Mental strength today: 18 of 100 (higher is stronger)

Laps
  08:57 to 12:10   3h 13m  Visual Studio Code
  12:55 to 17:30   4h 35m  Visual Studio Code
  22:50 to 23:58   1h 08m  Visual Studio Code
```

## Start

It runs on 64-bit Windows and is not on npm yet. Build the package once. You need [Rust](https://rustup.rs)
with the Visual Studio C++ build tools, and Node 18 or later.

```powershell
git clone https://github.com/thanoban/neurotrack-productivity-intelligence.git
cd neurotrack-productivity-intelligence
./npm/pack.ps1
npm install -g ./npm/neurotrack-local-0.2.0.tgz
neurotrack
```

To have it start by itself when you sign in to Windows, run `neurotrack autostart on`.

## Commands

| Command | What it does |
|---|---|
| `neurotrack` | Start tracking. Ctrl+C stops it. |
| `neurotrack day [yesterday]` | Show a day |
| `neurotrack week` | This week against the weeks before |
| `neurotrack patterns` | Weak points and trends over weeks |
| `neurotrack status` | What it sees right now |
| `neurotrack checkin` | Save mood, energy and stress, 1 to 5. Asks you, or takes `4 3 2 "note"` |
| `neurotrack react` | Three-minute reaction check in a small window |
| `neurotrack away meeting` | Say what your last time away was: meeting, reading, work, exercise or rest |
| `neurotrack sleep 23:30 07:10` | Save your sleep |
| `neurotrack sleep import FILE` | Read sleep from a watch: CSV, Fitbit JSON or Apple Health XML |
| `neurotrack remind breaks on` | Suggest a break after an hour, at a natural pause and never in a call |
| `neurotrack remind checkin on` | Ask how you are once a day |
| `neurotrack never add bank` | Never store window titles with this word. Cleans old ones too |
| `neurotrack start --background` / `stop` | Run without a window, and stop it |
| `neurotrack pause 30` / `resume` | Pause tracking |
| `neurotrack camera on` / `off` | Camera, off by default |
| `neurotrack ask "why was I tired?"` | Ask your local model |
| `neurotrack set titles false` | Stop storing window titles |
| `neurotrack recovery-key` | Show the key that opens your data. Keep it somewhere safe |
| `neurotrack export my-data.json` | Copy all your data out |
| `neurotrack delete today --yes` | Delete a day, or `all` |

## Connect other tools

**Key.** Programs that use HTTP need your key. Run `neurotrack key` to see it, and send it as
`Authorization: Bearer KEY`. MCP over standard input and output needs no key.

**Local models.** Start Ollama, LM Studio or llama.cpp, then use `neurotrack ask`. It is found automatically.
Only addresses on this computer work, and Ollama's cloud models are refused.

**MCP over standard input and output** (LM Studio, Claude Desktop and others):

```json
{ "mcpServers": { "neurotrack": { "command": "neurotrack", "args": ["mcp"] } } }
```

**MCP over HTTP** (n8n and others): `http://localhost:4747/mcp` while NeuroTrack runs, with the key as a bearer token.
If n8n runs in Docker, use `http://host.docker.internal:4747/mcp` and run `neurotrack set docker true`.

**Plain HTTP:** open `http://localhost:4747` for the list of addresses.

> An MCP client may use a model in the cloud. Then what it asks for leaves your computer. For that reason
> window titles and check-in notes are left out of MCP unless you turn on `mcp_titles` or `mcp_notes` with `neurotrack set`.

## How it works

```text
keyboard and mouse rhythm ─┐
windows, sound, mic, camera├─► totals per minute ─► one encrypted file ─► analysis when you ask
your check-ins            ─┘                                            │
                                         terminal, local API, MCP, local model
```

It is one Rust program, made to run all day. In a one-minute run with the camera off it used at most about 20 MB of
memory and 0.02% of the processor. More in the [plan](docs/PLAN.md).

## Privacy

- **Keyboard:** counts and timing only. Which key you pressed is never stored, and neither is any text.
- **Window titles** are stored by default and can show private things. Password managers are hidden. Browsers do not
  always mark private windows, so add words with `never add`, or turn titles off if that matters to you.
- **Camera:** off by default. Notes only whether someone is there and how close. No pictures are kept.
- **Sound:** only which app is playing, never the sound.
- **Network:** listens on this computer only and refuses requests from other websites and from programs without your key.
- **Data file:** `~/.neurotrack/data.db` is encrypted. Its key is locked to your Windows account, so a copy of the
  file is useless elsewhere. A program that already runs as you can still open it. If you reinstall Windows, you need
  the recovery key. A file from version 0.1 is encrypted the first time you start this version.

## Limits

- The research supports attention, tiredness and daily rhythm fairly well, and stress and low mood only weakly.
- How much each signal counts is a reasoned starting point, not medically tested. After 60 days with a check-in,
  it tries weights fitted to you, and uses them only if they guess your later check-ins better.
- Time when tracking was off or paused is shown as not tracked, and is never counted as rest.
- The camera is not yet tested on a real webcam, and `ask` is not yet tested with a real local model.
- Windows can hide typing in apps that run as administrator, so that time may be missing.

Use it only on yourself. Tracking someone else without their clear consent is wrong and often illegal.

## Develop

`cargo test` runs the tests.

| Folder | What is in it |
|---|---|
| `src/collect` | Windows tracking and the camera |
| `src/analyze.rs`, `src/personal.rs` | Laps, patterns, the six readings, weights fitted to you |
| `src/store.rs`, `src/crypto.rs` | The encrypted data file |
| `src/server.rs`, `src/mcp.rs`, `src/model.rs` | Local API, MCP and the local model link |
| `data/evidence.json` | The studies behind each reading |
| `npm` | The package that starts it with one command |

[Plan](docs/PLAN.md) | [Research](docs/RESEARCH.md) | [Contributing](CONTRIBUTING.md) | [Security](SECURITY.md)

## Licence

Free and open source under the [MIT licence](LICENSE). The libraries inside keep their
[own licences](THIRD_PARTY_LICENSES.txt).
