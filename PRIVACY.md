# Privacy

Kitab Reader is local-first. This page says exactly what it does with your data.

- **Your files stay on your computer.** Kitab reads documents from your disk and never uploads them.
- **No telemetry.** Kitab does not collect usage data, analytics or crash reports. If it hits a problem, a note of what went wrong is written to the `crash` folder in its data folder, and goes nowhere unless you send it yourself.
- **Update check, on unless you turn it off.** Ten seconds after Kitab opens, and every six hours while it stays open, it asks Kitab's website (`kitab.t21.dev/latest.json`), GitHub's public API (`api.github.com/repos/t21dev/kitab/releases/latest`) and GitHub's latest-release page (`github.com/t21dev/kitab/releases/latest`, only to see which version it points to) for the latest release number and its notes; asking all three means one of them being down, busy or behind doesn't matter. The requests carry nothing about you or your files; Cloudflare (which hosts the website) and GitHub see your IP address, as with any web request. Turn it off in Settings › About › Check on start-up; Check now still works when you press it. Kitab never downloads or installs an update by itself. When you press Install (Windows installer and macOS), it downloads the new version from the release on GitHub, checks it against the release's SHA-256 checksums, and installs it when Kitab quits or you press Restart now; elsewhere Download opens the release page in your browser. **The Microsoft Store and Flatpak versions don't check at all**: the Store or Flatpak brings their updates.
- **Nothing else goes out unless you turn it on.** Each of these says so where you turn it on:
  - **Remote images** in a Markdown or EPUB file: per file, when you allow them.
  - **Online revocation checks** for digital signatures: contact the certificate authority's OCSP or CRL server named in the certificate.
  - **Links** you click open in your browser after Kitab asks the first time for each site.
  - **Look up** in the right-click menu: choosing a site there (Wikipedia, Wiktionary, Google, DuckDuckGo, Bing, Google Translate or DeepL) opens it in your browser with the text you selected, so that site sees the text. Choose which sites are listed, or turn Look up off, in Settings › Reading › Look up.
  - **Wikipedia and Wiktionary inside Kitab**, off until you turn on Settings › Reading › Look up › Show Wikipedia and Wiktionary inside Kitab: choosing one of them then asks that wiki's public API (`<language>.wikipedia.org` or `<language>.wiktionary.org`) for the selected text and shows the answer in a card. The request carries the text and Kitab's name and version, nothing about you; the Wikimedia Foundation sees your IP address, as with any web request. Answers are kept in memory until Kitab closes, not on disk.
- **Signing keys stay local.** Kitab uses your certificate files or your system's certificate store to sign on your computer. It never sends keys or passwords anywhere and never stores a password unless you ask it to remember it in your system's credential store.
- **Private reading** (Settings › Reading, off by default): while it's on, Kitab adds nothing to that list for the files you open: no Recent entry, reading position, reading time, search index, tabs to reopen, bookmarks or marks. What was stored before stays until you use Settings › Advanced › Clear history.
- **What Kitab stores, in its data folder:** your library list, reading positions, tabs, bookmarks, highlights and notes, settings, a cache of page thumbnails, and a search index of your books' text, how long you read each day, the certificates you chose to trust for signatures (`trusted-certs/`), and, while you have changes not yet saved (form fields, Markdown edits), a copy of them for crash recovery (`recovery/`, removed when you save or close). Delete the folder and all of it is gone. In portable mode, the folder sits next to the app. Settings › Advanced › Back up writes your settings, library (search index included) and trusted certificates to a file wherever you choose, but not your documents or the page thumbnails; a restore keeps the data it replaced in `before-restore/` in the data folder until the next restore.

| Platform | Data folder |
|---|---|
| Windows | `%APPDATA%\t21\Kitab` |
| macOS | `~/Library/Application Support/dev.t21.kitab` |
| Linux | `$XDG_DATA_HOME/kitab` (usually `~/.local/share/kitab`) |

Questions: open an issue at https://github.com/t21dev/kitab.
