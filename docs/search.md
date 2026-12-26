# Search syntax

Press Ctrl+F to open the search box in your default scope. To search just the current folder by
starting to type in the file list, turn on **Settings › Search › Type to search**. After you press
Down to move into the results, typing in the list leaves the query alone.

Press Esc to clear the query and all filters and return to the file list. Backspace edits the
text, then removes filter tokens one at a time. Press it again when the box is empty to exit search.
Holding Backspace won't take you to the parent folder when search ends.

The panel below the box picks the scope (this folder, subfolders or the whole computer) and the
filters; Alt+Down moves into it. Each scope lists the names that contain the words as
typed; names that only have their letters in order (`rprt` for `report`) wait under "Similar results"
until it is opened, and show right away when nothing matches as typed. Start with `'` (`'report`) for
exact matches only. Filters can also be typed and combined:

| Filter | Example | Meaning |
| --- | --- | --- |
| `type:` | `type:image;video`, `type:folder` | Kind of file: folder, document, image, audio, video, archive, code, app |
| `ext:` or `*.` | `ext:pdf;docx`, `*.png` | File extension |
| `size:` | `size:>10mb`, `size:1mb..10mb`, `size:large` | File size (`empty`, `tiny`, `small`, `medium`, `large`, `huge`, `gigantic` as in Everything) |
| `dm:` | `dm:today`, `dm:7d`, `dm:2026-11`, `dm:>2026-01-01` | Date modified: a keyword, the last N hours/days/weeks, or a date range |
| `tag:` | `tag:work`, `tag:work,later`, `tag:"to do"` | Has any of these tags; `tag:work tag:later` has both |
| `file:` / `folder:` | `folder: photos` | Only files or only folders |
| `folder\name` | `docs\report` | Name inside a folder whose name matches `docs` |
| `content:` | `content:"due date"` | Text inside files, including PDF and Office documents (this folder and subfolders) |

Wildcards work as in File Explorer, in every scope: `*` stands for any run of characters (or none)
and `?` for exactly one, and the pattern covers the whole name, in any case. `report*` finds names
that start with "report", `a*b` names that start with "a" and end with "b", `*.png` every PNG, and
`*.*` everything (also names without a dot).

With filters but no name (`ext:pdf dm:7d`), results are listed newest first. Date keywords also work
in the interface language (今天, 本周, 本週…). On the whole computer, what you open often ranks higher;
turn it off or clear it in Settings › Search.

On Windows, turn on **Everything integration** in Settings › Search to use the running
[Everything](https://www.voidtools.com/) app’s index for This PC. Arke uses the default instance
of Everything 1.4.1 or later for fixed NTFS and ReFS drives it covers. Arke indexes other drives
itself. Both apps’ exclusions apply on covered drives. If Everything stops, Arke takes over;
results may be incomplete while it catches up. Folder and subfolder searches are unchanged.
