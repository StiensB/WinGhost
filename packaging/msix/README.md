# MSIX packaging assets

`AppxManifest.xml` is a packaging template. Its default identity is intentionally
a valid-looking placeholder, not a publishable identity. Before a signed release,
set `-IdentityName` to the reserved package identity and `-Publisher` to the exact
subject of the signing certificate. The publisher and certificate subject must
match for Windows to trust the package.

The PNGs in `Assets` are WinGhost tile assets matching the application icon.
Do not change their filenames or the manifest asset paths without updating the
manifest as well.

Build an unsigned package for packaging validation when the Windows SDK supplies
`MakeAppx.exe`:

```powershell
.\scripts\package-msix.ps1
```

The script never creates, discovers, or uses a test certificate. To opt in to
signing, explicitly supply a PFX path (or set `WINGHOST_SIGN_CERTIFICATE`) and,
if needed, `WINGHOST_SIGN_CERTIFICATE_PASSWORD`. `SignTool.exe` is additionally
required. An optional HTTPS `-TimestampUrl` enables timestamping. The
placeholder-identity unsigned MSIX is not a recommended end-user installation
path.
