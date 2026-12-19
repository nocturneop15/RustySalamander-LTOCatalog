# LTO Catalog for RustySalamander

A RustySalamander plugin for LTFS tapes in LTO tape libraries and standalone LTO drives. It is written for an IBM TS3100 (SAS) with two LTO-5 drives, and works with any SCSI medium changer, several of them, and drives without one.

- **Back up and archive** folders and files onto tapes, checked after writing; an archive deletes what is safely on the tapes. See [Backing up and archiving](#backing-up-and-archiving).
- **Browse every tape offline.** A catalog (SQLite) keeps what each tape's LTFS volume holds. Plugins → *Open tape catalog* opens it on two folders, **By tape** (the tapes by barcode) and **[By job](#browsing-by-job)** (the backups and archives by name, however many tapes each is on), and you can browse them without loading any tape. The catalog opens, and is searched, while a backup, check, format or import runs (RustySalamander 0.9.20 or later; before, the plugin's commands wait for the job).
- **The robot loads tapes by itself.** Copying from a tape (F5, F3, dragging out) or onto one has the library load it into a free drive. With two drives, two tapes are used at once. Files are read in the order they lie on the tape.
- **Standalone drives too.** A drive outside any library is used for tapes you put in by hand; the plugin recognises which tape it is. See [Libraries and standalone drives](#libraries-and-standalone-drives).
- **Search the catalog** by a part of a name or a mask (`*.mkv`), on every tape or one; copy what is found straight out of the results.
- **Format several tapes in one job,** ticked from the tapes in the libraries and drives. A tape with files is formatted only when its settings let it be overwritten.
- **Right-click on tapes** for the plugin's commands (RustySalamander 0.9.9-beta or later).
- **Tape settings and retention.** Each tape is *appendable* (it takes new files) or closed, *overwritable* or not, and can keep its data for a number of days. A backup whose ticked tapes are full goes on with the tapes the settings allow. See [Tape settings](#tape-settings).
- **Missing tapes are asked for.** When a job needs a tape that no library or drive has, a window says where it can go (a library's mail slot, a standalone drive) and what the drives hold: *Retry*, *Skip this tape* or *Cancel*.
- **Native LTFS, no driver.** The plugin reads and writes LTFS 2.4 itself through Windows' SCSI pass-through: labels, indexes, appending files, formatting. IBM's or HPE's LTFS software isn't needed.

It is a separate project from RustySalamander and isn't one of its official plugins.

## Contents

| Folder | What |
|---|---|
| `crates/lto-scsi` | SCSI commands for tape drives and changers, Windows pass-through, the `Library` that loads tapes on demand, the `Site` of every library and standalone drive |
| `crates/ltfs` | the LTFS format: labels, the index (XML), reading, appending, formatting |
| `crates/lto-catalog` | the offline catalog (SQLite, built in) |
| `crates/lto-archive` | jobs both the plugin and `ltocat` use: inventory, import, read, write, format |
| `crates/lto-sim` | simulated libraries and standalone drives answering the same SCSI commands, for tests and for trying the plugin without hardware ([SIMULATOR.md](SIMULATOR.md)) |
| `plugin` | the RustySalamander plugin (`ltocatalog.spl`) |
| `tools/ltocat` | the command line, for checking the library and for work without the program |

## Build

Builds run on Windows 10/11, 64-bit. You need:

1. **Rust** through [rustup](https://rustup.rs), with the **GNU host**: install rustup with `rustup-init.exe --default-host x86_64-pc-windows-gnu`, or after installing run `rustup set default-host x86_64-pc-windows-gnu`. `rust-toolchain.toml` then picks the stable toolchain and the `x86_64-pc-windows-gnu` target on its own.
2. **MinGW-w64** (the GNU target's linker and C compiler): [WinLibs](https://winlibs.com), `winget install BrechtSanders.WinLibs.POSIX.UCRT`. `env.ps1` puts the WinLibs that winget installed on PATH; any other MinGW-w64 gcc already on PATH works too (the automatic build uses MSYS2's UCRT64 one).
3. **An internet connection** for the first build: Cargo fetches the dependencies, including RustySalamander's shared crates from [its repository](https://github.com/nocturneop15/RustySalamander) at the tag `v0.9.23-beta`. No copy of RustySalamander is needed next to this folder.

```powershell
git clone https://github.com/nocturneop15/RustySalamander-LTOCatalog
cd RustySalamander-LTOCatalog
. .\env.ps1          # MinGW on PATH; temporary files into target\tmp
cargo test --workspace   # build and run the tests (on the simulated library, SIMULATOR.md)
.\package.ps1        # release build → target\release\dist: the plugin folder and its release zip
```

**Automatic build:** GitHub Actions (`.github/workflows/build.yml`) builds, tests and packages every push and pull request the same way; the release zip is kept with each run under **Artifacts**.

**A newer RustySalamander:** to build against a later release of the program's crates, change the tag `v0.9.23-beta` everywhere in `Cargo.toml` (also in the `epaint` patch, where there is one) and run `cargo update`.

Releases are tagged `ltocatalog-v<version>`, with `ltocatalog-<version>-api<interface>.zip` (the plugin folder the program installs and updates) and `ltocatalog-<version>.zip` (the `plugins` folder, for the library machine) attached; the changes are in [CHANGELOG.md](CHANGELOG.md).

## Release

Only the project's owner can release, because it takes RustySalamander's signing key: from 0.9.25-beta the program installs and updates an official plugin only from a zip signed with that key. Each release, step by step:

1. Raise `version` in the root `Cargo.toml` (the workspace's; the plugin and `ltocat` share it) and describe the changes at the top of [CHANGELOG.md](CHANGELOG.md), under that version.
2. `. .\env.ps1`, `cargo test --workspace`, then `.\package.ps1`: the zip `target\release\dist\ltocatalog-<version>-api<interface>.zip` (the plugin folder the program installs), and `target\release\dist\ltocatalog-<version>.zip` (the `plugins` folder with `ltocat`, for the library machine).
3. **Sign it: `.\sign.ps1`** (in this folder). minisign asks for the signing key's password (the key: `%USERPROFILE%\.minisign\rustysalamander.key`; minisign: `winget install jedisct1.minisign`). It writes `<zip>.minisig` next to the zip and checks it with the public key. A release without this file can't be installed.
4. Commit and push, then publish the release with the zip **and its `.minisig`**:
   ```powershell
   gh release create ltocatalog-v<version> target\release\dist\ltocatalog-<version>-api<interface>.zip target\release\dist\ltocatalog-<version>-api<interface>.zip.minisig target\release\dist\ltocatalog-<version>.zip --latest --title "<name> plugin <version>" --notes-file notes.md
   ```
   The notes say what changed and end with the line `<!-- rustysalamander-program: <PROGRAM_MIN> .. <PROGRAM_MAX> -->`, the two constants of the plugin in `plugin\src\lib.rs` (either side left empty when the constant is empty): the program versions it works with, so an older program isn't offered it.

**The list of official plugins.** RustySalamander's repository holds [`plugins/official.toml`](https://github.com/nocturneop15/RustySalamander/blob/main/plugins/official.toml), the signed list of official plugins the program offers in Settings → Plugins. An ordinary release **doesn't change it**: the program finds the newest release by its tag. It has to change, in RustySalamander's repository, when:

- the plugin's name or description changes: in [rustysalamander-plugin.toml](rustysalamander-plugin.toml) and in its entry in `official.toml` alike;
- it moves to another repository, or its tags or changelog path change: there, in `UPDATES` in `plugin\src\lib.rs` and in [rustysalamander-plugin.toml](rustysalamander-plugin.toml) alike.

Then, in RustySalamander's repository: edit the plugin's entry in `plugins/official.toml`; **sign the list: `tools\sign.ps1 -Official`** (the password again; it raises the list's serial and sets its date six months ahead); `cargo test -p sal-app official` (it checks the list's signature and that it matches the plugins); commit `plugins/official.toml` with `plugins/official.toml.minisig` and push to `main`, where the program reads it. The list can never go back to a lower serial.

## Installing

1. Unzip `ltocatalog-<version>.zip` into the RustySalamander folder (the one with `rustysalamander.exe`): `plugins\ltocatalog` lands among the other plugins, with `ltocat.exe` and this README, the CHANGELOG and SIMULATOR.md in it, where it finds the plugin's catalog and settings by itself. RustySalamander's update check (Help → Check for updates) keeps both up to date. To type just `ltocat`, add `<RustySalamander folder>\plugins\ltocatalog` to PATH. An `ltocat.exe` next to `rustysalamander.exe`, from a release before 0.4.1, is no longer updated: delete it.
2. **Run RustySalamander as administrator.** SCSI pass-through needs it.
3. The tape drives need their Windows driver, so that `\\.\Tape0` and `\\.\Tape1` exist; IBM's tape driver or Windows' own LTO driver both work. The changer needs no driver. Without one, the plugin reaches it through the SAS adapter (the TS3100's changer is LUN 1 of the first drive).

## First use on the library (step by step)

Check the hardware with `ltocat` first, in an administrator prompt. Until step 4, nothing is moved or written. In `plugins\ltocatalog` (or next to `rustysalamander.exe`), `ltocat` uses the plugin's catalog and library settings; anywhere else, tell it where the program is with `--program <RustySalamander folder>` (or name a catalog with `--catalog <file>`):

```text
ltocat devices          the drives (with serial numbers) and the changers Windows shows
ltocat selftest         opens the libraries, matches their drives to \\.\TapeN, lists standalone drives
ltocat inventory        where every tape is
ltocat import <barcode> loads one tape and reads its index (if it holds LTFS)
```

If `devices` doesn't find the changer, give it explicitly: `--changer scsi:<port>:<bus>:<target>:1` (several: comma-separated). `devices` prints each drive's `scsi:` address, and the changer is usually the same address with LUN 1. Give the same value in the plugin under Plugins → *Library settings…*. Without a changer found, the drives are used as standalone drives.

Then, **with a scratch tape whose contents don't matter**:

```text
ltocat format <barcode> --name Test        erases it; asks for the barcode again
ltocat put <folder> <barcode>\test          writes a folder
ltocat get <barcode>\test <empty folder>    reads it back; compare with the original
```

If possible, check the tape with another LTFS program (IBM Spectrum Archive / `ltfs` on Linux) before trusting it with real data.

Then in RustySalamander: Plugins → *Open tape catalog*, *Import tapes…*, and copy as usual.

## Libraries and standalone drives

Every changer and tape drive the computer has is used. Each changer claims the drives that report their serial numbers to it; the drives no changer claims are **standalone**, and tapes are put into them by hand. Any mix works: one library, several, standalone drives only, or both.

- **A job finds its tape** in a drive that already holds it (in a library or standalone), else in a library, whose robot loads it. The same barcode in two libraries is noted in the status; the first library's tape is used.
- **Which tape is in a standalone drive** (it has no barcode reader): the barcode in the cartridge memory (libraries, *Format a tape…* and most LTFS software write it), else the LTFS volume's UUID if the catalog has seen it, else the volume serial of the tape's VOL1 label (the barcode's first six characters), matched to a barcode in the catalog. What was found is remembered per cartridge (by its serial number in the cartridge memory), so a tape is read once, not at every job. A tape that can't be told apart is shown as *a tape that can't be identified* and isn't used.
- **A tape that isn't there** is asked for: the window names the libraries' mail slots and the standalone drives, and what each drive holds. When every standalone drive holds another tape, the one used least recently is ejected first, to make room; a tape ejected this way isn't loaded again until someone takes it out or puts a tape in.
- **While a job uses a standalone drive**, its eject button is locked.
- **Formatting a new tape in a standalone drive:** a tape with no LTFS volume and no barcode in its memory is taken as the barcode you typed. A tape that is recognised as another one is never formatted in its place. The format writes the barcode into the cartridge memory, so the tape is recognised from then on.
- **Before any format** (in a library too) the cartridge in the drive must be shown to be the tape: it holds the LTFS volume the catalog has for that barcode, or its memory holds the whole barcode. A cartridge holding another tape's volume, or another volume than the catalog has, is never formatted. A blank cartridge, or one whose label can't be read, is formatted only after a second question that names the drive (`ltocat format`: type the barcode again).
- **One program at a time** drives a library and its drives: the plugin (in one RustySalamander window) or `ltocat`. The other one says the devices are in use; close it, or the program holding them, first. Other LTFS software doesn't know about this: don't run it on the same library at the same time.
- **A magazine changed while a tape was in a drive** may leave no free slot for that tape. When the drive is needed, the tape then goes into the mail slot: take it out when you like. If the mail slot is full too (or its door is open), the job stops and says which tape has nowhere to go.
- **Ejecting** (Plugins → *Eject a tape…*, `ltocat eject`): a library moves the tape to its mail slot, a standalone drive ejects it.
- **Libraries or drives connected while the program runs** are found by *Inventory the libraries and drives* or *Library status* (when no job is running).
- **Inventory reads what the library already knows**: the barcodes it read when its doors or magazines were last closed. After tapes or magazines were changed in a way the library may not have noticed, use **Rescan the libraries' barcodes** (`ltocat inventory --rescan`): the library scans every slot again (INITIALIZE ELEMENT STATUS), which takes a few minutes, and is waited for while it says it is busy. The log says how long the library took; a library that answers within seconds didn't scan the slots then, it kept what it read before.
- **Green tapes: the catalog is sure about them.** Once the libraries' barcodes were rescanned (in this session), a tape is shown green in the list of tapes and in the *Back up or archive* dialog when the last time it was loaded, the cartridge held just what the catalog has for it (the same volume and index, or no volume), and it hasn't left the libraries since. Formatting and writing a tape confirm it too. A tape that leaves the library, or that the catalog was found wrong about, stops being green until it is loaded again. The tint in the list of tapes needs RustySalamander 0.9.20 or later; the dialog shows it with any version.

## Trying it without a library

A simulated TS3100 with six tapes (and, if you like, more libraries and standalone drives) stands in for the hardware: set `LTOCATALOG_SIM=1` before starting RustySalamander, or give `ltocat` `--sim <file>`. See **[SIMULATOR.md](SIMULATOR.md)**: what is simulated, where its files are, moving tapes by hand (`sim-move`), damaging them (`sim-damage`), and what to try.

## Where things are kept

Wherever RustySalamander keeps its settings, so the plugin is as portable as the program:

- **Portable (the default):** `catalog.sqlite` and `settings` in the plugin's folder, `plugins\ltocatalog`. Nothing is written outside the program's folder.
- **Multi-user mode** (RustySalamander's Settings → General → Settings location; `multiuser.toml` next to the program): in each user's `%APPDATA%\RustySalamander\plugins\ltocatalog`. Switching moves both files there.
- *Library settings…* can put the catalog elsewhere; `ltocat --program` then uses that one too. **Keep the live catalog on a local disk** and back up copies of `catalog.sqlite` to a share. A catalog on a share works only from one computer at a time: there it keeps a rollback journal instead of SQLite's write-ahead log (which can't work over a network), and every change is written through.
- **A new version may have to upgrade the catalog.** It first copies it next to itself, with everything in it, as `catalog.schema-<version>.<date>-<time>.sqlite` (the time is UTC), and checks the copy; without a good copy nothing is changed, and a failed upgrade is taken back. The first start then takes longer with a large catalog. *Library status* and the log name the copy. Copies are never deleted by the plugin.
  - **To go back** to the version before: close the program and `ltocat`, take away `catalog.sqlite` with its `catalog.sqlite-wal` and `catalog.sqlite-shm`, and rename the copy to `catalog.sqlite`. What was written onto tapes since isn't in it: import those tapes again.
  - A catalog written by a newer version is refused, unchanged: update the plugin (and `ltocat`). Versions up to 0.5.7 don't check this.
- `ltocat` finds them through the program's folder (its own folder, or `--program`), the same way the plugin does; `--catalog`, `--changer` and `--drives` override what the plugin's settings say.

## How it works with the tapes

- **Reading.** Tapes already in a drive are read first. Each tape's files are read in their order on the tape, so it isn't wound back and forth.
- **Writing.** Files are appended to the data partition in 512 KiB records. While the tape writes, the next files are read from disk into a buffer (*Library settings…*: *While writing onto tapes, read ahead from disk*, 256 MB by default, 0 to turn it off), so a slow disk (a network share, many small files) doesn't stop the tape. When the disk is the slower side, the records go to the tape at about the disk's speed, keeping the buffer about half full, so the drive streams at a speed of its range instead of stopping and winding back (shoe-shining); a buffer that runs empty is filled to half before the tape gets more. Every 5 seconds the detailed log says how full it is, which side waited for the other, the pace and how often the buffer ran empty. After a copy, a new index is written to the data partition, then over the index partition's index, and the volume coherency attribute (MAM 0x080C) is updated, as other LTFS programs do. A cancelled or failed copy still ends with a consistent index; the file being written when it stopped isn't in it.
- **Deleting and renaming** change only the index. LTFS never frees space on a tape.
- **Import never gives a barcode another volume** than the catalog has for it: if a tape was formatted again elsewhere, *Forget tape* first, then import it.
- **A tape that was erased behind the catalog's back** (by a library's test, or formatted for something else) holds no LTFS volume, but the catalog still lists its old files. When it is imported or used, you are asked *Tape not formatted*: **Clear its listing** removes its files from the catalog and resets its settings (appendable, not overwritable, no retention, no damage noted), as for a tape imported for the first time, and it can then be formatted or taken for a backup like any blank tape. Its note and location stay. **Keep it** (the default) changes nothing, in case the cartridge in the drive isn't really that tape. `ltocat` asks you to type the barcode instead.
- **Format never erases what it can't see:** it loads the tape and reads its index first. Every index this program writes carries the tape's settings (overwritable, retention) and when they were set; the stricter of those and the catalog's decide, unless the catalog's were changed after the tape was last written. A tape of the catalog's whose label or index can't be read isn't formatted; to erase it anyway, *Forget tape* first, then format it and confirm.
- **A tape holding another LTFS volume** than the catalog has for it (formatted again elsewhere, or by a version before 0.3.5, which on a library whose drive Windows saw twice could format the tape in the other drive, so the catalog has the volumes under the wrong barcodes) is asked about the same way (*Another volume on the tape*): **Clear its listing** clears the catalog's listing and settings of the barcode, and of the barcode the catalog had that volume under, then records the volume on the tape as the barcode's. That other tape records its own volume when it is next imported.
- **Before any change**, the tape's newest index is compared with the catalog. If another program changed the tape, the catalog is updated from the tape and the change isn't made, so you can look first.
- **An index whose writing was cut short** (power gone while it was written) is passed over: the newest whole index before it is used, not the older one in the index partition. A tape that gives an older generation than the catalog recorded (its newest index gone) is treated as damaged: read-only, and the catalog keeps its newer listing.
- **Tapes that are refused for writing:** write-protected tapes, locked volumes, volumes where another program stored files in the index partition, and tapes whose [settings](#tape-settings) say they aren't appendable. Reading them works.
- **Copying out of a tape** writes each file to a temporary file next to where it goes, and gives it its name only once the tape gave all of it and its SHA-256 (when the tape keeps one) is what was written: a tape error, data that came back different, a full disk or Cancel leaves a file that was there as it was. The target folder is resolved once to where it really is, and it and the folders under it are held open (they can't be renamed or swapped) while the copy runs. Names that would lead out of the target folder (`..`, a device such as `CON`) are refused, and nothing is written through a link or a junction. `ltocat get` leaves files already there alone (and stops) unless given `--overwrite`; in the program, the copy goes through the program's own folder, which asks before replacing.
- **Names** that Windows can't have (`:` `?` `*`, a trailing dot…) are shown with those characters in the Unicode private-use area, and written back unchanged.

## Backing up and archiving

*Plugins → Back up or archive…* opens a dialog in sections:

- **Do:** *Back up* (the files stay where they are) or *Archive* (the files will be deleted from their original location once they are on the tapes).
- **Name:** the folder on the tapes, *Backup* or *Archive* unless you type another (`\` makes folders in it), with the date and time appended unless you untick it: `Backup 2026-11-16 10.00.05` (to the second, so two backups never share a folder by chance; a tape that already holds the folder isn't written). Under it, a folder backed up alone keeps its name (`…\Documents\…`), items of one folder go into that folder's name, items from several folders right into it. The dialog shows the folder it will be. Without the date, a later backup of the same name goes into the same folder and replaces its files of the same name.
- **Options:**
  - all files, or only those whose Archive attribute is set (changed since the last backup that cleared it); folders without it are made on the tape only where a changed file goes;
  - *Clear the Archive attribute of the files backed up* (the default): cleared once a file is on a tape, so the next "only Archive" backup takes only what changed since (incremental); unticked, it stays (differential). A file that changed while it was written keeps its attribute;
  - *Check the data right after it is written:* before a tape is unloaded, its files are read back and compared byte for byte with the files on disk;
  - *Keep the data on the tapes for … days* (0, the default: as each tape's settings say): every tape the job writes gets at least this [retention](#tape-settings), before its first file goes on, so even a job cut short leaves its data kept. A longer retention a tape already has stays. Until it runs out the tape isn't erased; then it becomes overwritable by itself.
- **Delete** (only for Archive): *without asking, once the data is checked*, or *ask before deleting, once everything is written and checked*. An archive always checks the data: only the files read back the same are deleted. Each is deleted only while it is still the very file that was read back (the same file on disk, its size and time unchanged), checked and deleted through one handle; a file with alternate data streams (a downloaded file's *Zone.Identifier*, for one), which the tape doesn't hold, stays, and so does a folder with a named stream of its own. With the check, a file's Archive attribute is cleared only once it was read back the same. Deleted for good, not to the Recycle Bin, and so are the folders left empty; a file changed since it was written or checked stays, and so do the folders the items were in. Nothing is deleted after Cancel.
- **Files and folders:** the items selected in the file panel (the active one, else the other), or its folder when nothing is selected, ticked; **Browse…** adds a file or folder from anywhere.
- **Tapes:** the appendable LTFS tapes in the libraries and drives, with their free space, notes and settings, and the tapes not formatted yet (blank, in another format, or never read), marked *to be formatted*. Ticking any of these asks to type *ERASE*, once for all of them, before the job can start; each is formatted only when its turn comes, and one that turns out to hold LTFS files is left alone and named in the report. The ones ticked are filled in barcode order. A file goes onto a tape whole; one that doesn't fit on the rest of a tape goes onto the next. When the ticked tapes are full, the backup goes on with **the pool**: the catalog's other tapes whose [settings](#tape-settings) let them take it (not damaged, not write-protected), those in a library or drive first:
  1. an appendable LTFS tape with room for the next file is added to, without asking. One outside the libraries is asked for, like any missing tape: put it in and press *Retry*, or *Skip this tape* for the next one;
  2. a tape in a library that may be erased (overwritable, or its retention has run out) is erased and reused after you confirm (*Erase and use it*; *Use another tape* passes it over).

  When the pool has nothing left, a window lists **every tape in the libraries and drives** to choose the next ones from. It reads them again every few seconds, so a changed magazine or a tape put into the mail slot or a drive shows up by itself (if not: *Rescan the libraries*). Tick one or more; they are used in barcode order, each only when its turn comes:
  - an empty LTFS tape is used at once, and one with files that is overwritable and has room is added to: nothing on it is erased;
  - a blank tape, one in another format, or one the catalog never read is formatted (named by its barcode). One *ERASE* typed in the window confirms all of them. One that turns out to be an empty LTFS tape is used as it is; one with LTFS files is left alone, and named when the window opens again;
  - the others are greyed out with the reason: files that may not be erased, full, damaged, write-protected, not appendable, a barcode on two cartridges, or failed in this backup.

While it runs, the status bar shows the files, the data and the average speed, and *Cancel* stops it: what was written stays on the tapes, with its index.

- **The report** comes at the end whatever happened, in a window whose result is green when everything was backed up (and checked, and deleted) and red when not: what was found, each tape with its files and data, the tapes that failed, the check and what was deleted, and how many files had each kind of problem. *Save full report…* saves the whole of it with every file name.
- **A tape that fails** during a backup (it can't be read or written) is noted as damaged, and you are asked whether to go on with another tape. What the failed tape's last index holds is safe there; everything after it is written onto the next tape.
- **The index along the way:** every 100 GB the index is written, so a failure (power, a crash) loses at most that much. By default it goes only to the end of the data, as IBM LTFS does while a tape is mounted: a stop of a few seconds. *Library settings…* can have it written into the index partition too, as at the end of each tape; the tape then moves there and back each time, a minute or two. Either way, the index at the end of each tape is written into both partitions.

From the command line: `ltocat backup <folder> [<barcode>...] [--archive-only] [--keep-archive] [--index data|both] [--retention <days>] [--check] [--name <name>] [--no-date] [--read-ahead <MB>]`, and `ltocat archive <folder> …` (checks, then deletes after asking; `--yes` doesn't ask, `--keep-source` only checks). Barcodes of unformatted tapes may be given too: *ERASE* has to be typed first, also with `--yes`.

## Browsing by job

Every backup and archive writes into a top folder of its own, on each tape it needs. **By job** in the catalog shows these folders by name, merged from all the tapes: a backup on five tapes is one folder.

- **Copying out** (F5, F3, dragging out) reads each file from the tape that has it, tape by tape; a tape in no library or drive is asked for by its barcode (*Retry*, *Skip this tape*, *Cancel*). The copy has the job's folders, without barcodes.
- **A file on several tapes** is shown once, the newest; of two equal copies, the one on a tape in a library or drive is read.
- **Nothing is changed here:** copying onto tapes, deleting, renaming and making folders work under **By tape**.
- Backups of the same name without a date share a folder, so they are one job. A top folder copied onto a tape by hand shows up as a job too; files right in a tape's root only under By tape.

## Tape settings

*Plugins → Tape settings…* (also on tapes' context menu; `ltocat tape <barcode>... [--appendable yes|no] [--overwritable yes|no] [--retention <days>]`) keeps, for each tape, with its note:

- **Appendable** (on for every tape at first): new files may be written onto it until it is full. A tape that isn't appendable is closed: nothing is copied or backed up onto it, and nothing on it is deleted or renamed (each of those writes onto the tape). It isn't offered for backups, and a backup never takes it from the pool. Reading it works as before.
- **Overwritable** (off at first): what the tape holds may be erased, by *Format tapes…* or by a backup reusing it from the pool (after you confirm). A tape without files can always be formatted: there is nothing on it to keep.
- **Retention** (days, 0 for none): how long the tape's data is kept after the tape was last written. Until then the tape isn't erased, even when it is overwritable. Each write starts the period again, so the newest data is kept for the whole of it. The lists show it as *kept until <date>*. To erase the tape sooner, shorten or clear the retention in its settings: nothing else does. **Once it runs out, the tape is overwritable by itself**, ticked or not (the lists say *overwritable: its retention ran out*); to keep it longer, lengthen the retention, or set it to 0 and leave *Overwritable* unticked. A backup or archive can set the retention of the tapes it writes (*Keep the data on the tapes for … days*).

Format refuses a protected tape and says which setting to change. The tape lists, *Library status* and `ltocat tapes` show the settings that differ from a new tape's (*not appendable*, *overwritable*, *kept until …*).

**Upgrading:** the catalog gets the settings the first time a version with them opens it. Every tape is then appendable and not overwritable, so *Format tapes…* no longer erases a tape the catalog has files on until you make it overwritable. Tapes without files format as before.

## Damaged tapes

LTO drives retry and correct errors themselves; the plugin only sees what a drive gave up on (a *medium error*), and that goes into the detailed log with the drive's sense codes.

- **One copy of the index can't be read.** LTFS keeps the label and the index in both partitions. When one partition's can't be read, the other's is used and a warning says so before the job goes on (in a modal window from RustySalamander 0.9.10; a separate window before). The tape is then used read-only. If the copy read is older than what the catalog lists (the newest index was at the end of the data), the catalog keeps the newer listing, and the warning says which files can't be read from the tape.
- **Check tapes** (*Plugins → Check tapes…*, `ltocat verify <barcode>...`) reads every file of the tapes ticked, in their order on the tape, and lists the files that can't be read; the others are read on. Each file written by this program keeps the SHA-256 of its data on the tape (the LTFS extended attribute `ltfs.hash.sha256sum`, as IBM's LTFS names it); the check compares it and lists apart the files read without an error whose data isn't what was written. Files without one (written by other software, or by earlier versions) are only shown to be readable; the report says how many. Nothing is written. A full LTO-5 tape takes about 2 hours.
- **What the drives report (TapeAlert).** After each use of a drive, its TapeAlert flags are read: "the tape is damaged", "the tape is nearing the end of its life", "the drive needs cleaning", hardware faults. They are shown with the command's result (after a copy, in a window of their own).
- **Damaged in the catalog.** Read or write failures, an index that can't be read, files a check couldn't read, and what TapeAlert says about a tape are noted against the tape: the tape lists in the forms and *Library status* show "Damaged: …" (`ltocat tapes`: DAMAGED). A check that reads the whole tape without a fault removes the note.
- **On the simulator,** `sim-damage` damages a tape, to see all this without a damaged one: see [SIMULATOR.md](SIMULATOR.md#damaging-a-tape-sim-damage).

## The detailed log

`ltocatalog.log`, next to the catalog (see above), records what the plugin does with the tapes: every SCSI command (data records summed up), what each partition of a tape holds when it is mounted, every index written, the catalog compared with the tape, the loads, the backups file by file, the commands, questions and errors. It is on by default and can be turned off in *Library settings…*. At 64 MB it is renamed `ltocatalog.1.log` (four older files are kept). `ltocat` writes `ltocat.log` in the same folder (or `--log <file>`).

**Every job has a log of its own**, in the `logs` folder next to the main log: `logs\backup 2026-12-04 10.15.30.log`, named by the job and when it began. Jobs are backups and archives, *Check tapes*, *Format tapes*, *Import tapes*, and copying files onto or out of tapes (`ltocat`'s `backup`, `archive`, `verify`, `format`, `import`, `get` and `put`, as `ltocat backup …`). Everything the job does is there, from its settings to its last line, including the reading ahead from disk. The main log keeps the rest (browsing, inventories, ejecting, settings, the questions of the dialogs) and says where each job's log is (`format: logged in "…"`, `command format_do: done; its log: "…"`). The newest 200 job logs are kept. When something goes wrong on a tape, the job's log says what happened; the logs hold file and folder names, so look through it before sending it to anyone.

## Safety

- Only a device that says it is a tape drive gets tape commands, and only a medium changer changer commands; a disk named by mistake in *Library settings…* is left out (*Library status* says so).
- The catalog is always a file in a folder that exists, never a device (`NUL`, `\\.\PhysicalDrive0`) or a folder.
- Barcodes are letters A–Z and digits; volume names and device names have no control characters.

## Tested hardware

Tested with an **IBM TS3100** tape library (SAS) with LTO-5 drives. The automated tests run against the simulator, which follows the SCSI standards (SSC-4, SMC-3).

Not tested on real hardware yet:

- **Standalone drives:** loading and ejecting by hand, the eject lock, and reading the cartridge serial number and barcode from the cartridge memory.
- **Several libraries** connected at once.

## License

GPL-2.0-or-later, like RustySalamander. SQLite (built in) is in the public domain.
