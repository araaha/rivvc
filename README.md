# rivvc

A fast image viewer for Wayland: PNG, JPEG, GIF, WebP, AVIF, JPEG XL and SVG,
animations included.

![The gallery, with two images marked](docs/gallery.png)
![The viewer](docs/viewer.png)

## Speed

Medians on a Ryzen 7 8845HS at 2880x1800, against swayimg 5.7 with its default
settings, up to the first picture handed to the compositor:

| | rivvc | swayimg |
|---|---|---|
| one JPEG | 24 ms | 147 ms |
| a folder of 1,600 JPEGs of 3000x2000 | 30 ms | 237 ms |
| the same, program and libraries dropped from the disk cache where possible | 39 ms | 314 ms |
| next image, from the key press | 11 ms | 42 ms |
| memory, browsing that folder | 794 MB | 429 MB |

rivvc keeps decoded images and thumbnails around, up to `memory_limit` in
`[viewer]` (512 MB) and in `[thumbnails]` (256 MB); lower them to use less.

## Build

Needs a Rust toolchain and libxkbcommon, FreeType, fontconfig, libpng,
libjpeg-turbo and libwebp with their development files.

    cargo build --release

AVIF, JPEG XL and SVG need libavif, libjxl and librsvg (with cairo) when such a
file is opened; without them, only those files cannot be shown.

## Usage

    rivvc [-g|--gallery] [--] <file|directory>...

Files are shown in the order given; a directory stands for its files in natural
order. A left click on the left or right third of the window goes back or on,
the wheel zooms at the pointer and the middle button drags.

The folder is followed as it changes: new files appear, deleted ones go, renamed
ones keep their place in an order of your own, and an image that is written
again is reloaded. New files only appear if you opened the directory, or a file
in it with `adjacent = true`.

## Gallery

`Enter` switches between the viewer and a grid of thumbnails, keeping the image
selected; `--gallery` or `[gallery] start` begins there. It is used with the
keyboard only:

| Keys | What they do |
|---|---|
| `h` `j` `k` `l`, arrows | move |
| `Ctrl+j` / `Ctrl+k`, with arrows too | a page down / up |
| `Ctrl+d` / `Ctrl+u` | half a page down / up |
| `0` / `$` | leftmost / rightmost in the row |
| `gg` / `G` | first / last |
| `=` / `-` (also keypad) | larger / smaller thumbnails |
| `Enter` | view the image |
| `[m` / `]m` | previous / next marked |

Thumbnails are cached in `$XDG_CACHE_HOME/rivvc` (or `~/.cache/rivvc`) and are
prepared while you look at images; see `[thumbnails]` in the example.

### Order

These act on the marked files, or on the one under the cursor. Marked files that
are apart are gathered first.

| Keys | What they do |
|---|---|
| `H` `J` `K` `L` | move left, down, up, right; `5L` moves five places |
| `d`, then `p` / `P` | cut, then paste after / before the cursor; `Esc` puts back what is cut |
| `12gm` | move to position 12 |
| `gH` / `gL` | move to the start / end |
| `s` | swap the two marked files, also if marked with `v` |
| `u` / `Ctrl+r` | undo / redo any of these moves, or `D` |
| `gs` | back to the natural order of the names |
| `W` | rename the files to match the order |

The order of a folder is saved as you go, in `$XDG_STATE_HOME/rivvc` (or
`~/.local/state/rivvc`), and used the next time you open the folder, or a file in
it with `adjacent = true`. The files are not touched. New ones come last.

`W` does touch them: it gives the images the names `001.jpg`, `002.png` and so
on. It first tells how many files would be renamed, and only `y` does it. Files
that are not images keep their names, and nothing is ever overwritten: if a name
is taken by a file that is not in the list, nothing is renamed. If rivvc or the
computer stops halfway, the old names are put back when the folder is opened with
rivvc again. `u` does not undo a renaming.

## Marks

These work in the viewer and the gallery. The bar tells how many files are
marked, and the gallery outlines them.

| Keys | What they do |
|---|---|
| `m` | mark or unmark the file |
| `Tab` / `Shift+Tab` | mark, or unmark if marked, and go on / go back and unmark |
| `M` | mark everything from the last file marked or unmarked with these to this one |
| `v` | visual selection: mark from here to wherever you go; `v` again keeps it, `Esc` undoes it |
| `Ctrl+m` | invert the marks |
| `U` | unmark all; `Ctrl+u` too in the viewer |
| `N` | next marked file; `]m` too in the gallery |
| `P` | previous marked file in the viewer; `[m` in the gallery |
| `D` | remove the marked files, or this one, from the list; nothing happens on disk, and `u` brings them back (`Ctrl+r` redoes it) |
| `Q` | print the paths of the marked files, or this one, one per line, and quit |

Any other change to the marks, leaving for the other view, or running a command
on them ends a visual selection and keeps it. Nothing wraps around.

## Configuration

`$XDG_CONFIG_HOME/rivvc/config.toml`, or `~/.config/rivvc/config.toml`.
[config.example.toml](config.example.toml) lists every option, key and action
with the defaults.
A file with a syntax error, or one that cannot be read, is ignored as a whole.
Then, or if any key binding in it cannot be used, nothing is bound to `exec`,
`X` included.

`RIVVC_TRACE=1` prints timings to stderr.

## Keys

| Keys | What they do |
|---|---|
| `q` | quit |
| `n` `<Space>` / `p` `<BS>` | next / previous |
| `gg` / `G` | first / last |
| `]` / `[` | ten on / back |
| `h` `j` `k` `l`, arrows | pan |
| the same with Ctrl | pan by a page |
| `=` / `-` (also keypad) | zoom in / out |
| `+` | 100% |
| `w` `W` `F` `e` `E` | scale: optimal, fit, fill, width, height |
| `z` | centre |
| `,` / `.` | rotate left / right |
| `H` / `V` | flip horizontally / vertically |
| `a` | antialiasing |
| `A` | squares behind transparent parts |
| `s` | start or stop the slideshow |
| `Ctrl+Space`, `Ctrl+a` | pause or play the animation |
| `Ctrl+n` / `Ctrl+p` | next / previous frame |
| `r` | read the file again |
| `Ctrl+6` | back to the image shown before |
| `f` | fullscreen |
| `Ctrl+s` | status bar, which goes over the image |
| `X` | run `garbage put` on the marked files, or this one (moves them to the trash) |

`X` acts only on what you were shown when you typed it. It does nothing but say
so while another image is loading, or if the image or the marks had changed and
were not on screen yet (say `m` and `X` at once). Marked files can be out of
sight, so their number has to have been in the bar; with the bar hidden, `X`
needs every marked file to be fully in sight in the gallery, and does not run on
marks in the viewer. A command whose files another one is still working on is
ignored. When no file is left, the window says that.

A count before a key repeats it: `5n`, `10l`, `3=`; `5G` goes to the fifth file.

Holding a key repeats it, whatever it does. That includes `X`: held, it moves one
file after another to the trash, each once it has been on screen and the command
before has ended. It stops if the command fails.

## License

[MIT](LICENSE)
