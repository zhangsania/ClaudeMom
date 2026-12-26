# Claude Desktop pin and message forwarding

YClaude 0.1.30 pins Claude Desktop **19.39161.7**, Code **2.1.354** and
Agent SDK **0.3.354**. The Windows x64 MSIX and macOS Universal ZIP contain
the same engine manifest commit, `953b9dcc1f3e9f855ae1ace54305cac95e733823`.
The supported Mac target is Apple Silicon. The Desktop download buttons
show both pinned versions. From a source checkout with Node.js 22 or newer:

```text
node scripts/download-desktop.mjs --list
node scripts/download-desktop.mjs --version 19.39161.7 --platform win32-x64 --dest desktop-downloads
node scripts/download-desktop.mjs --version 19.39161.7 --platform darwin-arm64 --dest desktop-downloads
```

The downloader saves the official Windows update package or macOS application
archive. It checks the pinned size and SHA-256, does not fall back to another
version, and does not install or run Claude Desktop. To add another version,
verify its official package URL, size and SHA-256, then add an entry to
`scripts/desktop-releases.json`.

The in-app downloader expects these files below the configured download origin.
Stage the verified files before distributing a build.

- `desktop/19.39161.7/windows-x64.msix`
- `desktop/19.39161.7/macos-universal.zip`
- `code/2.1.354/windows-x64.exe.zst`

On Windows x64, launch requires an existing Desktop installation. YClaude
checks the version, executable and `resources/app.asar` hashes and verifies the
compressed and decoded Code package. An eligible older standalone installation
is updated in place, replacing the executable last. An interrupted installation
may require a retry. Store, newer or unrecognized installations are left in
place and a separate managed copy is used. Verification failure stops launch.
On macOS the ZIP is available for manual installation. Automatic repair and
Code cache replacement apply to Windows x64 only.

Selected changes from BigPizzaV3/ClaudeMom at `389872096d3cdc3d7dedbe98aa63593788a0456f`
cover Windows discovery, Node launchers and local artifact management. Managed
Desktop keeps its own `typed-artifacts` directory beside the state file. Restricted
preview uses a sandboxed, script-free iframe. HTML, ZIP and single-file downloads
retain the original content. Treat downloaded files as untrusted when opening
them outside the viewer. This integration adds no external content hosts.

ClaudeMom keeps incoming `POST /v1/messages` bodies byte for byte by default.
The gateway must accept the model ID supplied by the client. Set
`CLAUDE_LOCAL_PRESERVE_MESSAGE_BODY=0` in ClaudeMom's launch environment to
restore the legacy model mapping and request sanitization. ClaudeMom uses its
existing gateway authentication and transport in either case.
`POST /v1/messages/count_tokens` always forwards its raw body to the configured
gateway. The gateway must support that endpoint; Mom returns its response
without a local estimate, including when the gateway returns an error.

In full desktop mode, ClaudeMom denies third-party HTTPS tunnels and does
not forward unhandled official web/API requests. The local gateway listener
forwards only `POST /v1/messages` and `POST /v1/messages/count_tokens`.
Existing local responses and selected public Claude UI assets and component
downloads remain available. Third-party connectors, previews or other
features may fail where they use the local proxy. This policy does not
restrict programs that connect independently of ClaudeMom.

ClaudeMom sets `DISABLE_AUTOUPDATER=1` in the launch environment for the
embedded Code client. For full desktop mode, its local proxy answers Desktop
update feed requests with no update and blocks Desktop application packages.
Official UI assets and Code, SSH and VM component downloads remain available.
Third-party gateway mode uses Desktop's launch configuration for its own updater.
ClaudeMom does not write system update policies or require administrator access
for these settings. They do not change Microsoft Store updates or ClaudeMom's
own updater.

For the Sub2API create-key dialog, stage the finished ClaudeMom installers at
versioned URLs on the gateway's web origin. For example:

```dotenv
VITE_CLAUDEMOM_WINDOWS_DOWNLOAD=/downloads/claudemom/ClaudeMom_custom_x64-setup.exe
VITE_CLAUDEMOM_MACOS_DOWNLOAD=/downloads/claudemom/ClaudeMom_custom_arm64.dmg
```

Set these values when building the gateway frontend. Serve the exact files
with the gateway's static asset override or from its web proxy, and verify
that each URL returns the installer before promoting the frontend. Leave the
value unset for any platform without a distributable installer; the create-key
dialog will omit that link. These URLs refer to the modified ClaudeMom
installers, not the separately downloaded Claude Desktop packages.

The Apple App Store listing for Claude is not the native Claude Desktop
installer. Apple's last-compatible downloads do not let customers choose an
arbitrary Desktop release. The Microsoft Store listing for Claude
(`9P6K58THS811`) advertises no selectable version in WinGet. Use the pinned
official Desktop packages above rather than either store for an exact client
version.

This fork uses the updater feed at
`https://github.com/zhangsania/ClaudeMom/releases/latest/download/latest.json`
and its own Tauri updater public key. A release must be built and signed with
the matching private key in the publishing repository's Actions secrets. On
macOS it also requires the publisher's Apple signing and notarization
credentials. Upstream releases are not accepted as updates for this fork.
