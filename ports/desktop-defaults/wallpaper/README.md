# Default wallpaper

The `cosmic-bg` package's defaults name `system76-cosmic-dark.png` and `-light.png`, which the
`cosmic-wallpapers` package does not contain, so a fresh desktop was plain grey.

These three files are the image's defaults for `com.system76.CosmicBackground`, `.Dark` and
`.Light`, naming installed pictures. `scripts/mkfs-f2fs-populated.py` puts them under
`/usr/local/share/cosmic`, which comes before `/usr/share` in `XDG_DATA_DIRS`: no package owns
them, so `apk upgrade` leaves them alone. cosmic-config takes the first directory that has
`<component>/v1` and nothing from the ones behind it, so a key added to the package's `v1`
directory later has to be added here too. A user's own choice (`~/.config/cosmic`) wins as before.

The `cosmicapk` suite fails when a default names a picture that is not installed.
