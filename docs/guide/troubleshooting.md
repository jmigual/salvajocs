# Troubleshooting

Common problems, with cause and fix. Back to the [guide index](README.md).

## The restore says a wineserver is running

The message is "a wineserver is running: close every Wine and Proton program first". A restore that
includes registry keys for a Wine prefix edits `user.reg`. Wine keeps the registry in memory and
saves it again later, which would overwrite the change. salvajocs refuses and writes nothing. It
checks again after the safety backup, which can take long, so a game started meanwhile also stops
the restore before the first write; the safety backup is then kept.

Close every Wine and Proton game, then restore again. salvajocs checks for any `wineserver`
process on the machine, not only the one of the prefix.

Backing up is not blocked. What the scan reads from `user.reg` can be up to 30 seconds old if a
game is running.

## "Salvajocs is already running"

Only one salvajocs runs at a time per cache folder, because two copies share the files a backup
is staged in. Copies with different cache folders, such as a Flatpak and an AppImage, can run side
by side. Switch to the window that is open and click **Close** here. If there is no window, look
for a `salvajocs` process, such as one that is minimized or on another desktop, and end it.

## Wrong encryption password

The prompt shows "Wrong encryption password." Type the encryption password again. If you stored it
in the keyring and later changed it, the prompt asks again and stores the new one.

If you lost the encryption password, the repository cannot be opened. Without it the data is
unreadable.

## "This repository was set up without one"

A repository without a password is opened with the empty password, the same as restic's
`--insecure-no-password`. When [Settings](settings.md#repository) says the repository has none and
you type a password for it, the check fails with "Wrong encryption password. This repository was
set up without one; salvajocs cannot add one." salvajocs cannot add a password or change one.
Nothing is written, so the repository is not changed or broken, and you can clear the field and
keep using it.

To add a password, use restic outside salvajocs:

```
restic -r <repository> --insecure-no-password key passwd
```

`<repository>` is the location in restic's own syntax (a local path, `rest:`, `rclone:`, `s3:`
and so on) with restic's own credentials, not salvajocs's `opendal:` strings and options. This
needs restic 0.17 or newer. The project does not test this step, so copy the repository first.

Then, on every PC that uses the repository, open [Settings](settings.md#repository), type the new
password and click **Apply**. The prompt at startup does not change the saved mode, which stays
**None**, so it would ask again every session.

## "The repository could not be opened"

The red message in the window includes the reason: a folder that is unreadable, a network error,
or bad credentials for a remote backend. Fix the cause and click **Retry**. To point salvajocs at
another repository, use [Settings](settings.md#repository).

"The server refused the login. Check the user name and password." means the storage server
rejected the login of your server or storage account, not the encryption password. Correct the
login fields, such as **Server password**, in [Settings](settings.md#repository) and click
**Apply**.

## The backup makes no progress

"No progress for 2 min: the repository has not confirmed an upload of 32.0 MiB" means the server
has not answered yet. One request may take 10 minutes, and it is tried again up to 5 times. Click
**Cancel backup** to stop waiting.

- If your connection is slow, the upload may need more than 10 minutes. Raise `timeout` in the
  repository's [Advanced options](advanced-options.md), for example to `30m`.
- If other uploads to the server are fast, look at what is between this PC and the server. A
  reverse proxy can hold or drop a large upload. Upload a file of 50 MB to the same server in
  another way, such as its web page, to check.

## "No repository at ..."

The repository in the config does not exist any more: it was deleted or moved, or its drive is not
mounted. If it is on a drive, mount it and click **Retry**. Otherwise click **Open Settings**,
then in **Repository** keep the location to create a new repository there, or enter another
location, and click **Apply**. salvajocs does not create a repository unless you confirm it.

## The keyring does not work

salvajocs asks for the password every time you start it. This is expected on Linux without a
Secret Service daemon (such as GNOME Keyring or KWallet). A warning "Could not store a secret in
the keyring" means the store refused the value. The Windows Credential Manager rejects values over
2560 bytes. In both cases the password mode becomes "Asked once per session".

## The scan finds no games

- Check the bottom left of the window. "Manifest: loading" means wait. "Manifest: not available"
  means the game list could not be downloaded and there is no cached copy. Only
  [custom games](custom-games.md) are scanned until the download works. The first start needs
  network access.
- Steam may be somewhere salvajocs does not look. It looks in `~/.steam/steam`,
  `~/.local/share/Steam` and the Flatpak Steam folder. If `$HOME` is not where Steam lives (as in
  some containers), add the Steam folder as a **Steam library** in
  [Settings](settings.md#steam-libraries).
- Games on another drive or library need that library added as a **Steam library**. salvajocs does
  not read Steam's list of libraries.
- Non-Steam games, and Wine games that Steam does not manage, need a prefix. Add a **Wine prefix**
  in Settings, or set the prefix on a [custom game](custom-games.md). On Linux, Heroic, Lutris and
  Bottles prefixes are found by themselves. If one is missing, check that it is ticked under
  **Settings**, **Roots**, [Found by salvajocs](settings.md#found-by-salvajocs).
- A game that has never been run has no save files yet.

## Scan problems in yellow

| Message | Cause and fix |
| --- | --- |
| the Wine prefix has several users (...) and none is steamuser | The prefix has several user folders in `drive_c/users`, and salvajocs cannot tell which is yours. It accepts several only when one is named `steamuser`. |
| the Wine prefix has no user yet | The game never ran in this prefix. Start it once. |
| not a Wine prefix | The folder lacks `drive_c/users`, or `system.reg`, `user.reg` and `dosdevices` are all missing. Check the path. |
| cannot be read | The OS refused access. Fix the permissions. |

## Unreadable folders

The line under a game says "N unreadable paths (the files may be incomplete)" when a folder could
not be read, for example because of permissions. The backup still runs with the files that could be
read. Fix the permissions and back up again.

## A file or the game is skipped on restore

The restore plan lists each skipped item with its reason. The common causes are:

- "game not found under any root": the file belongs in the game's install folder and salvajocs
  cannot find the game. Add the Steam library or games folder in
  [Settings](settings.md#roots).
- "no target on this machine": there is no prefix, so the files of the Windows build have nowhere
  to go. Choose a prefix in [Restore](restore.md#targets), or use the mapping dialog for
  [Cross-OS restore](cross-os-restore.md).
- "registry: no Windows target": the registry keys need a Windows or Wine target. Restore into a
  prefix to include them.

## The prefix has no user, or has several

On restore, an error mentions "no user directory in prefix" or "several users in prefix". Run the
game once in that prefix to create its user folder. A prefix with several users works only if one
is named `steamuser`.

## sftp is missing on Windows

The `sftp` service of the OpenDAL backend is not built for Windows. It needs a Unix-only SSH
library. The backend list on Windows does not show it, and the dialog says so. You cannot open the
repository with `opendal:sftp` from a Windows build, but you can reach the same server folder with
rclone.

To reach the same SFTP server from Windows, use rclone:

1. Install rclone on the Windows PC. It must be on your `PATH`.
2. Run `rclone config`. Make a new remote of type `sftp`, and enter the host, the user and the
   key or password of the server. rclone checks the server key only when `known_hosts_file` is
   set in the remote. Set it to your `known_hosts` file to keep the check that `opendal:sftp`
   does by default.
3. In salvajocs, pick the **rclone remote** backend. Pick the remote in the **Remote** list, or
   type `remote:path` in **Location**. Use the folder that the other machine uses. If the other
   machine uses `root` `/srv/games`, type `remote:/srv/games`. Start the path with `/`, or rclone
   reads it from the home folder.

salvajocs starts `rclone serve restic` itself. The data on the server is the same, so a Linux PC
can keep `opendal:sftp` on the same folder. See
[rclone remote](advanced-options.md#rclone-remote) for the options.

## The Unity settings did not come across

Unity keeps its settings (`PlayerPrefs`) in the registry on Windows and in a file on Linux.
salvajocs does not convert them. See
[Cross-OS restore](cross-os-restore.md#the-unity-playerprefs-limit).

## A restore went wrong

Restore the snapshot tagged `pre-restore` for that game. See [Restore](restore.md#undo).
