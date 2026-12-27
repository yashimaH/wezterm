# Console Host

This directory contains a copy of built artifacts from the Microsoft
Terminal project which is provided by Microsoft under the terms
of the MIT license.

Why are they here?  At the time of writing, the conpty implementation
that ships with windows is lacking support for mouse reporting but
that support is available in the opensource project so it is desirable
to point to that so that we can enable mouse reporting in wezterm.

It looks like we'll eventually be able to drop this once Windows
and/or the build for the terminal project make some more progress.

https://github.com/wezterm/wezterm/issues/1927

## Current version

`1.25.261221001`, the x64 files from
`Microsoft.Windows.Console.ConPTY.1.25.261221001.nupkg`, attached to
https://github.com/microsoft/terminal/releases/tag/v1.25.3551.0

## Updating

1. Download the `Microsoft.Windows.Console.ConPTY` nupkg from a stable
   (not preview) release at https://github.com/microsoft/terminal/releases
   and check its SHA-256 against the digest shown on the release page.
2. A nupkg is a zip file. Extract it and copy these two files here. Always
   replace both from the same package:
   - `runtimes/win-x64/native/conpty.dll`
   - `build/native/runtimes/x64/OpenConsole.exe`
3. Check that both have a valid Microsoft signature and the same version:

   ```powershell
   Get-Item conpty.dll, OpenConsole.exe | ForEach-Object {
     $_.VersionInfo.FileVersion
     Get-AuthenticodeSignature $_
   }
   ```

4. Update the version above and in `docs/changelog.md`.
