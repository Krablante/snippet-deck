![Privacy](https://img.shields.io/badge/Category-Privacy-505477) [![EN](https://img.shields.io/badge/Language-EN-505477)](PRIVACY.md) [![RU](https://img.shields.io/badge/Language-RU-714857)](docs/ru/PRIVACY.md)

# SnippetDeck privacy

SnippetDeck expands text you type into editable fields. The Android accessibility service and desktop keyboard agent observe enough input to recognize triggers. They do not store or upload the text you type in other apps. Snippets you create are stored locally on your device.

On Linux Wayland sessions, the desktop agent reads physical keyboard events from `/dev/input/event*` to recognize triggers, which requires read access to those devices granted by the user. This observes all keyboard input on the machine, including text typed into other apps; the agent keeps only a short trigger buffer in memory and does not store or upload other typed text.

## Optional Google Drive sync

If you choose **Connect Google Drive**, SnippetDeck requests the `drive.appdata` permission. It can read and write only its own app-data folder in your Google Drive, not your other Drive files. To sync devices, it sends your snippets, aliases, expansions, enabled states, timestamps, deletion records, and random device identifiers to that folder. The files count against your Google Drive storage. Google processes and stores this data under your Google account; **SnippetDeck does not end-to-end encrypt it**. The SnippetDeck maintainer has no server that receives the library or your Google tokens.

On Android, Google Play services handles authorization. On desktop, the app opens the system browser for Google sign-in and stores a refresh token in the operating system's credential store when available. If no persistent credential store is available, authorization lasts only for the current app session. Tokens are never included in exported backups. Disconnecting stops future sync on that device and keeps its local snippets; it does not remove files already in Google Drive. You can revoke access in your [Google Account's connected apps](https://myaccount.google.com/connections) and delete the app's hidden data through Google Drive's app management controls.

## Other data flows

Android's system backup and device transfer can include your local library and appearance settings when enabled in your device's backup settings. The operating system and its backup provider handle that copy separately from SnippetDeck's optional Drive sync. Sync identities and tokens are excluded from the app's system backup.

On Android and desktop, SnippetDeck contacts GitHub to check public release metadata and downloads an installer only with your approval. No snippet content is included in update requests. Manual file and clipboard backups contain your snippets and go only where you choose to save or paste them. Desktop uses the system clipboard for text with line breaks or tabs; Windows also uses it for long single-line text. Local clipboard managers may retain that text.

There is no analytics, advertising, SnippetDeck account, or SnippetDeck backend. For questions or privacy requests, open a [GitHub issue](https://github.com/Krablante/snippet-deck/issues).

[← Project overview](README.md) · [Guide](docs/GUIDE.md)
