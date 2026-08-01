# WinGhost

WinGhost is a Rust 2024 Cargo workspace. Build the native Windows foundation with:

```powershell
C:\Users\brays\.cargo\bin\cargo.exe build --release
```

The previous Direct2D prototype is retained under `legacy\direct2d-prototype`; it
is not part of the active build.

## Terminal core

The application-owned `winghost-terminal` core wraps exactly
`alacritty_terminal = "=0.26.0"`.  It is pinned so terminal parsing, grid behavior, and the
adapter API stay reproducible while the application renderer is developed.  App/UI code receives
only WinGhost snapshot cells, cursor state, title, host events, and PTY response bytes; it does
not receive Alacritty types.

Windows sessions use direct `windows = "=0.62.2"` ConPTY bindings in
`winghost-platform`.  The default policy resolves `pwsh.exe` through the Windows search path,
falling back to `powershell.exe`; callers can supply an explicit custom command.  The child gets
`TERM=xterm-256color` only when neither its inherited nor explicitly supplied environment already
defines `TERM`, so an intentional caller value is never overwritten.

## GPU terminal renderer

`winghost-renderer` owns a `wgpu = "=30.0.0"` DX12-only surface for the existing Win32 HWND; it
does not use winit, D3D11, Direct2D interop, or a GUI toolkit.  It configures the surface on
resize, pauses while minimized, prefers an sRGB target, and uses an immutable
`winghost-terminal::TerminalSnapshot` on the UI thread.  Lost/outdated surfaces are configured
again, timeouts skip a frame, and GPU initialization failures fall back to a clear GDI error
message without disrupting ConPTY shutdown.

Glyph masks are rasterized by DirectWrite (`DWriteCreateFactory`) into a renderer-owned grayscale
atlas.  The resolver chooses JetBrains Mono, Cascadia Code, Consolas, then a DirectWrite system
font fallback. Standard and contextual ligature features are passed to DirectWrite within a
single cell only, so ligatures cannot consume adjacent terminal columns. Color emoji is currently
an explicit monochrome box placeholder rather than color-glyph rendering.

## Terminal interaction

WinGhost routes committed keyboard and IME text directly to ConPTY; it never locally echoes input.
Arrows, navigation keys, F1–F12, keypad application mode, Ctrl+C, and modifier forms follow the
active terminal modes. `Ctrl+Shift+C` copies a non-empty drag/Shift-arrow selection, and
`Ctrl+Shift+V` pastes Unicode clipboard text (normalizing CRLF and using bracketed paste when
requested). `Ctrl+Shift+F` is reserved for future find support. `Ctrl+Plus`, `Ctrl+Minus`, and
`Ctrl+Zero` change/reset the terminal grid scale.

Drag with the left mouse button selects when terminal mouse reporting is inactive. Wheel scrolling
then traverses retained terminal scrollback. When an application enables xterm SGR mouse reporting,
mouse buttons, motion, and wheel input are sent to it instead. The focused terminal alone shows a
cursor, and the renderer grid metrics are used for both ConPTY resize and terminal pixel-size
responses.

## Current limitations

Selection is limited to the visible snapshot; there is no independent scrollback selection UI.
Find is not implemented. OSC clipboard writes and reads, color queries, and hyperlink launches
remain denied or visibly surfaced to the host; hyperlinks are never opened automatically. Emoji
remains a monochrome box placeholder rather than color-glyph rendering.

## Windows support, privacy, and security

WinGhost requires Windows ConPTY, which is available on Windows 10 version 1809
(build 17763) and later. Native Mica window material targets Windows 11 build
22621 and later. On earlier Windows builds or when the DWM material request is
unavailable, WinGhost keeps a normal solid window background. The DX12 renderer
uses solid terminal rendering; if GPU initialization fails, it presents a clear
GDI error message while preserving orderly ConPTY shutdown.

Terminal-controlled OSC clipboard reads and writes are not granted clipboard
access. They are surfaced as host requests and the application denies them;
clipboard access is limited to the user's explicit copy and paste shortcuts.
OSC hyperlink requests are visibly reported and are never opened automatically.
This prevents terminal output from silently reading or replacing clipboard data
or launching a link.

## Release packaging

Create a validated portable release ZIP with Windows PowerShell:

```powershell
.\scripts\build-release.ps1
```

The script finds Cargo in `%USERPROFILE%\.cargo\bin\cargo.exe` or on `PATH`,
runs formatting, clippy, tests, and a release build, then creates
`dist\WinGhost-<version>-win-x64.zip`. The archive contains the executable,
this README, the project license, and `THIRD_PARTY_NOTICES.md`.

Create the Windows setup executable with Inno Setup 6.7.3:

```powershell
.\scripts\build-installer.ps1
```

The script first creates the validated portable release, then writes
`dist\installer\WinGhost-Setup-<version>-x64.exe`. The installer targets
64-bit Windows 10 version 1809 (build 17763) and later, creates a Start Menu
shortcut, and offers an unchecked desktop-shortcut option. It preserves
`%APPDATA%\WinGhost` configuration through upgrades and ordinary uninstalls;
the uninstaller separately asks before removing that data. The setup executable
is unsigned, so Windows SmartScreen may warn until a trusted code-signing
certificate is applied.

Mica remains a Windows 11 build 22621+ visual enhancement, not an installer
requirement; supported earlier Windows versions use the normal solid window
background.

MSIX packaging is deliberately separate and is not a recommended installation
path while its identity remains a placeholder and its package is unsigned:

```powershell
.\scripts\package-msix.ps1
```

It requires `MakeAppx.exe` from the Windows 10 or Windows 11 SDK. The output
uses the clearly marked placeholder package identity and is unsigned by default.
For a signed release, explicitly provide a trusted certificate PFX through
`-CertificatePath` or `WINGHOST_SIGN_CERTIFICATE`; `SignTool.exe` from the SDK
is then required. Do not commit certificate files or passwords. See
`packaging\msix\README.md` for identity and signing requirements. CI produces
only the portable ZIP; it does not sign, publish, or upload MSIX packages.

See `THIRD_PARTY_NOTICES.md` for the dependency-attribution and license-report
generation procedure.
