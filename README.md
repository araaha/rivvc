# rivvc

A fast image viewer for Wayland: PNG, JPEG, GIF (first frame) and WebP.

## Build

Needs a Rust toolchain and libxkbcommon, FreeType, fontconfig, libpng,
libjpeg-turbo and libwebp with their development files.

    cargo build --release

## Usage

    rivvc [-g|--gallery] [--] <file|directory>...

Files are shown in the order given; a directory stands for its files in natural
order. A left click on the left or right third of the window goes back or on,
the wheel zooms at the pointer and the middle button drags.

## Gallery

`Enter` switches between the viewer and a grid of thumbnails, keeping the image
selected; `--gallery` or `[gallery] start` begins there. It is used with the
keyboard only:

| Keys | What they do |
|---|---|
| `h` `j` `k` `l`, arrows | move |
| `Ctrl+j` / `Ctrl+k`, with arrows too | a page down / up |
| `gg` / `G` | first / last |
| `=` / `-` (also keypad) | larger / smaller thumbnails |
| `Enter` | view the image |

Thumbnails are cached in `$XDG_CACHE_HOME/rivvc` (or `~/.cache/rivvc`) and are
prepared while you look at images; see `[thumbnails]` in the example.

## Configuration

`$XDG_CONFIG_HOME/rivvc/config.toml`, or `~/.config/rivvc/config.toml`.
[config.example.toml](config.example.toml) lists every option, key and action
with the defaults.
A file with a syntax error, or one that cannot be read, is ignored as a whole,
and then nothing is bound to `exec`, `X` included.

`RIVVC_TRACE=1` prints timings to stderr.

## Keys

| Keys | What they do |
|---|---|
| `q` | quit |
| `n` `<Space>` / `p` `<BS>` | next / previous |
| `g` / `G` | first / last |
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
| `f` | fullscreen |
| `Ctrl+s` | status bar |
| `X` | run `garbage put` on the file (moves it to the trash) |

`X` does nothing but say so while another image is loading. When no file is
left, the window says that.

A count before a key repeats it: `5n`, `10l`, `3=`; `5G` goes to the fifth file.
