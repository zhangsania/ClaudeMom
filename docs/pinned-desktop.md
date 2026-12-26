# Claude Desktop pin and message forwarding

YClaude 0.1.33 pins Claude Desktop **19.39161.7**, Code **2.1.354** and
Agent SDK **0.3.354**. The Windows x64 MSIX and macOS Universal ZIP contain
the same engine manifest commit, `953b9dcc1f3e9f855ae1ace54305cac95e733823`.
The supported Mac target is Apple Silicon. The sidebar shows both pinned
versions above the install button. Maintainers can use the following source-only
commands with Node.js 22 or newer. The acquisition script contacts the original
package source and is separate from the managed app and Windows downloader.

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

The app and Windows download utility use `https://download.yueziyue.uk:8443/yclaude`.
Stage these verified files under that origin before distributing a build.

- `desktop/19.39161.7/windows-x64.msix`
- `desktop/19.39161.7/macos-universal.zip`
- `code/2.1.354/windows-x64.exe.zst`

Run `python scripts/prepare-desktop-mirror.py <yclaude-root> 19.39161.7 --mac-code <path/to/claude.app.tar.zst>`
on the staged packages. Use the signed Apple Silicon Code app archive. The
mirror stores it at `static/19.39161.7/objects/<code.sha256>` using the digest
in the darwin-arm64 release entry. The script checks each archive against the release manifest
and extracts the permitted static files from ion-dist.asar. Compare the resulting
manifest hashes and sizes with `crates/claude-local/runtime/desktop-mirror.mjs`.
The mirror serves the two platform indexes and SHA-256 objects under
`static/19.39161.7/`. Existing versions are verified in place.

The Rust and Node download paths use a dedicated CA in `mirror-ca.pem`. The
Windows download utility pins the leaf in `tools/YClaudeDownloads/Downloads.cs`.
Plan client updates before replacing either pin. No system trust change is needed.
Keep TCP 8443 reachable directly. The managed app rejects redirects, verifies
asset sizes and hashes, and never falls back to an official host.

On Windows x64 and Apple Silicon, **安装 Desktop 和 Code** installs or repairs
both components without a profile, Node.js or launching Claude. **启动 Claude**
performs the same checks before launch once the active profile, Node.js and
local proxy certificate are ready. Verified installs are reused.

On Windows x64, if Desktop is absent,
YClaude installs it in `%LOCALAPPDATA%\Programs\ClaudeMom\Desktop-19.39161.7`
and prepares Code in the current user's Desktop data directory before launch.
YClaude checks the Desktop version, the file inventory and the SHA-256 digests
of the executable, `resources/app.asar`, `resources/ion-dist.asar` and the
unpacked native binding. It also verifies the compressed and decoded Code package.
An eligible older standalone installation
is updated in place, replacing the executable last. An interrupted installation
may require a retry. Store, newer or unrecognized installations are left in
place and a separate managed copy is used. Verification failure stops launch.

For a Windows pin, derive `installedFiles` from the `app\` entries in the
verified MSIX's `AppxBlockMap.xml`. Strip the prefix, use forward slashes and
record each uncompressed size. Use the block map's literal names. In 19.39161.7
the ZIP directory stores `@ant` as `%40ant`, while Electron looks for
`app.asar.unpacked/node_modules/@ant/claude-native/claude-native-binding.node`
under `resources`. Two tray icons have the same escaping. Verify the two
additional file digests against the archive before updating the pin. The
installer repairs missing canonical paths without removing unrecognized files.

On Apple Silicon, YClaude stages Desktop under
`~/Applications/YClaude/Desktop-19.39161.7/Claude.app` and Code under
`~/Library/Application Support/Claude/claude-code/2.1.354/b8afcb8ba871/`.
The installer checks the package digests, key files and macOS signatures
before publishing each component. Existing personal and system Claude.app
copies remain in place. Intel Macs retain the manual Desktop workflow.
Mac distribution still requires the signed and notarized release job.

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
The restricted proxy loads the installed shell even when local API templates
are present. It serves installed assets first, then verified cached objects
and finally the pinned mirror. The installed shell is required at startup.
Third-party connectors, previews or other
features may fail where they use the local proxy. This policy does not
restrict programs that connect independently of ClaudeMom.

ClaudeMom sets `DISABLE_AUTOUPDATER=1` in the launch environment for the
embedded Code client. For full desktop mode, its local proxy answers Desktop
update feed requests with no update and blocks Desktop application packages.
The restricted proxy blocks official CDN and component downloads, including
SSH, VM images, fonts and model catalogs. Features that require an absent
component may be unavailable. YClaude provisions the pinned Windows Code package
through its dedicated downloader.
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
