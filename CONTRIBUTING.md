# Contributing

Thank you for helping. NeuroTrack is open source under the [MIT licence](LICENSE), and what you contribute is
shared under the same licence.

1. For anything large, open an issue first so we can agree on it.
2. Fork the repo, make a branch, and keep the change to one thing.
3. Run `cargo test` and `cargo clippy`. Add a test for what you changed.
4. Open a pull request that says what changes for the person using it.

**Rules the project keeps**

- Everything stays on the person's computer.
- Never store typed text, key codes, sound or pictures.
- Never name a medical condition. A new reading needs a cited study in `data/evidence.json`.
- Keep it light: under 30 MB of memory. Measure before and after.
- Never put real tracking data in issues, tests or pull requests. Use made-up data.

If you change the libraries, run `python npm/licenses.py` to update their licence list.
