# NeuroTrack: plan

One Rust program, `neurotrack`, that runs on your own computer, watches how you work, and shows you
what it means for your focus, strain and tiredness. Everything is stored in one local file.
You start it with one command, the way you start a local n8n.

## What the research says

Full findings and medical references: [RESEARCH.md](RESEARCH.md). The three that shaped the design:

- One shared stress model barely works on real office workers, and studies disagree on whether personal ones do
  better. So you are compared **only with your own last 28 days**, and personal weights must first prove themselves.
- Signals like these are not a diagnosis. So NeuroTrack rates six **areas** and never names a condition.
- A falsely low score can make people feel worse. So nothing is rated until your normal is known
  (3 days or more), and every reading shows what it is made of.

## What is recorded

| Source | Recorded | Never recorded |
|---|---|---|
| Apps | App in front, window title, start and end time | Screenshots, page content |
| Multitasking | Every app visible on any screen, which apps play sound, whether the mic or camera is in use | The sound itself |
| Keyboard | Counts by type (letter, correction, shortcut), hold time, gaps between keys | Which keys, any text |
| Mouse | Distance, speed, directness, clicks, scrolling | Positions |
| Camera (off until you turn it on) | Whether someone is there and how close, per minute | Pictures, video, face identity |
| You | Mood, energy, stress, note, reaction speed, sleep times, what time away was | |

If the camera is off, every reading still works from the other sources.

**Several things at once.** Trackers that only log the front window miss this. We sample every visible
window on every screen and every app playing sound, so "coding with docs open and a call running" is
stored as three things together. Moving between the same two apps counts as one task, not as distraction.

## Design

```
 input rhythm ─┐
 windows, sound├─► per-minute totals ─► encrypted SQLite, ~/.neurotrack/data.db
 mic, camera  ─┘                              │
                                        analysis, on request
                      ┌───────────────┬───────┴────────┬──────────────────┐
                  terminal       local HTTP API   MCP (stdio + HTTP)   local model
               neurotrack day    localhost:4747   LM Studio, n8n       Ollama, LM Studio
                                      │
                             dashboard (later)
```

**Why Rust:** it runs all day, so memory and battery matter; it talks to Windows directly; and it ships as
one file with no runtime to install.

**Light by design.** Budget: under 30 MB of memory and under 1% of the processor, with every feature on.
- Input is added to per-minute totals in memory. Single events are never queued or stored.
- Sampling adapts: 25 times a second while you use the mouse, twice a second when you are away.
- Nothing is analysed in the background. Readings are worked out when you or a tool asks for them.
- Sums over weeks are done inside SQLite, so history is never loaded into memory.
- One small async thread serves the API and MCP. The camera opens only if you turn it on, at its smallest picture size, once every 5 seconds.

**Privacy rules in the code**
- The server listens on this computer only and refuses requests that come from other websites.
- Key codes are turned into a type in memory straight away and are never written down.
- The model link accepts only addresses on this computer, and refuses Ollama's cloud models.
- The data file is encrypted, with its key locked to the Windows account. The API needs a key.
- MCP leaves out window titles and check-in notes unless you allow them, because an MCP client may use a cloud model.

## Readings

Six weak-point areas. For each, 50 is your usual and higher means more pressure on that area.

| Area | Signals used |
|---|---|
| Attention | app switches per hour, settled time, time drifting to media and social |
| Mental tiredness | gap between keys, corrections, key hold time, reaction speed |
| Stress | pointer speed traded against precision, typing rhythm, corrections |
| Low energy and mood | uneven rhythm, slower typing, shorter work laps, less activity |
| Sleep and body clock | time asleep and middle of sleep if known, else longest night gap; start time away from your usual, late-night use |
| Recovery | active hours, breaks, late-night use |

- **Mental strength** is 100 minus the average pressure, plus your check-in if you did one today.
- **Steadiness** works from day one: settled 5-minute blocks and how rarely you switch.
- **Laps** are stretches of work separated by at least 5 minutes away. **Peak hours** are when you are most
  active and when you are steadiest.
- Each signal is compared with your own median and spread, at the same time of day where there is enough data. It is
  limited so one odd signal cannot dominate, and very small changes never count.
- Time when tracking was off is never read as rest or sleep. Meetings and other work away from the screen count as work.

The weights are reasoned starting points, not validated. After 60 days with a check-in, weights fitted to you are tested on
later days they have not seen. They are used only if they beat both your own average and the general weights.

## Phases

1. **Done, 0.1:** Windows tracking, camera presence, database, six readings, patterns, check-in, terminal commands,
   local API, MCP, local model link, npm package file.
2. **Done, 0.2:** encryption, API key, start with Windows, break and check-in reminders, words never to record,
   labels for time away, weekly review, sleep import, personal weights, longer reaction check.
3. **Next:** dashboard on top of the local API.
4. **Later:** tired eyes from the camera (needs a face model file); browser extension for exact sites; macOS and Linux.

Not planned: voice analysis and screen recording. They take more privacy than they give back.
