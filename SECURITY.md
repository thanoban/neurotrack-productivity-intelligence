# Security

NeuroTrack holds very private data, so security reports are welcome.

Please do not describe a security problem in a public issue. Open an issue that says only
"I have a security report" and wait to be told where to send the details. Never include real tracking data.

Problems that matter most: another website or computer reading the data, typed text being stored,
or anything being sent out of the computer.

How the data is protected: the file is encrypted with SQLCipher, which uses Windows' own cryptography here. The key is
locked to your Windows account (DPAPI). The local API needs a key, listens on this computer only, and refuses other websites.

What is already known: a program that already runs under your Windows account can read the data, because it can do
anything you can. `neurotrack export` writes a plain, readable copy.
