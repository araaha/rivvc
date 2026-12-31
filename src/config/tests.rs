use std::fs;
use std::process::Command;

use super::*;
use crate::action::Action;
use crate::bar::ModuleColors;
use crate::keymap::parse_keys;
use crate::toml::Data;

/// The example of the module documentation.
const EXAMPLE: &str = r##"
background = "#242424"        # window background
scale = "fit"                 # "optimal", "fit", "fill", "width", "height"
[font]
family = "MesloLGS NF"        # a family name or the path of a font file
size = 14                     # 4 to 200; integer or float
[bar]
visible = true
position = "bottom"           # or "top"
left = ["mode", "name", "dimensions", "scale"]
center = []
right = ["marks", "keys", "index"]
[bar.colors]
background = "#242424"
foreground = "#ebdbb2"
mode = { fg = "#242424", bg = "#ebdbb2" }   # any module name; an unspecified fg/bg keeps the default
[thumbnails]
size = 128                    # 16 to 1024
cache_limit = 512             # MB
memory_limit = 256            # MB
background = "folder"         # "folder", "nearby", "off"
[gallery]
start = false                 # start in the gallery
selected = "#3c3836"          # behind the image with the cursor
border = "#ebdbb2"            # around it
mark = "#fb4934"              # marked images
placeholder = "#504945"       # thumbnail not there yet
failed = "#cc241d"            # file that cannot be decoded
[keys]
timeout = 1000                # ms for ambiguous sequences
[keys.viewer]
"n" = "next"
[keys.gallery]
"gg" = "first"
"<C-s>" = "toggle-bar"
"X" = "exec garbage put -q -- {files}"
"q" = "none"                  # unbinds
"##;

fn bound<'a>(config: &'a Config, mode: Mode, keys: &str) -> Option<&'a Action> {
    config.keys.get(mode, &parse_keys(keys).unwrap())
}

fn assert_default_settings(config: &Config) {
    let default = Config::default();
    assert_eq!(config.bar, default.bar);
    assert_eq!(config.thumbnails, default.thumbnails);
    assert_eq!(config.gallery, default.gallery);
    assert_eq!(config.font, default.font);
    assert_eq!(config.background, default.background);
    assert_eq!(config.scale, default.scale);
    assert_eq!(config.keys.timeout, default.keys.timeout);
}

#[test]
fn documented_example() {
    let (config, warnings) = Config::parse(EXAMPLE);
    assert_eq!(warnings, []);
    assert_default_settings(&config);
    assert_eq!(bound(&config, Mode::Viewer, "n"), Some(&Action::Next));
    assert_eq!(bound(&config, Mode::Gallery, "gg"), Some(&Action::First));
    assert_eq!(bound(&config, Mode::Gallery, "q"), None);
}

#[test]
fn reads_every_setting() {
    let (config, warnings) = Config::parse(
        r##"
background = "#01020304"
scale = "width"
font = { family = "Mono", size = 10.5 }
viewer = { checkerboard = true, slideshow_delay = 86400 }
[bar]
visible = false
position = "top"
left = []
center = ["path"]
right = ["order-modified"]
[bar.colors]
background = "#AbCdEf"
foreground = "#00000000"
mode = { bg = "#111111" }
name.fg = "#222222"
[thumbnails]
size = 16
cache_limit = 0
memory_limit = 1048576
background = "nearby"
[keys]
timeout = 0
viewer = { "zz" = "quit", "q" = "" }
"##,
    );
    assert_eq!(warnings, []);
    assert_eq!(config.background, 0x0401_0203);
    assert_eq!(config.scale, ScaleMode::Width);
    assert!(config.viewer.checkerboard);
    assert_eq!(config.viewer.slideshow_delay, 86_400);
    assert_eq!(config.font.family, "Mono");
    assert_eq!(config.font.size, 10.5);
    let bar = &config.bar;
    assert!(!bar.visible);
    assert_eq!(bar.position, Position::Top);
    assert_eq!(bar.left, []);
    assert_eq!(bar.center, [Module::Path]);
    assert_eq!(bar.right, [Module::OrderModified]);
    assert_eq!(bar.background, 0xffab_cdef);
    assert_eq!(bar.foreground, 0);
    assert_eq!(
        bar.module_colors[Module::Mode as usize],
        ModuleColors {
            fg: Some(0xff24_2424),
            bg: Some(0xff11_1111),
        }
    );
    assert_eq!(
        bar.module_colors[Module::Name as usize],
        ModuleColors {
            fg: Some(0xff22_2222),
            bg: None,
        }
    );
    assert_eq!(
        config.thumbnails,
        Thumbnails {
            size: 16,
            cache_limit: 0,
            memory_limit: 1 << 20,
            background: ThumbnailBackground::Nearby,
        }
    );
    assert_eq!(config.keys.timeout, Duration::ZERO);
    assert_eq!(bound(&config, Mode::Viewer, "zz"), Some(&Action::Quit));
    assert_eq!(bound(&config, Mode::Viewer, "q"), None);

    let (config, _) = Config::parse("thumbnails.background = \"off\"");
    assert_eq!(config.thumbnails.background, ThumbnailBackground::Off);
}

#[test]
fn bad_items_keep_their_default() {
    for line in [
        "nope = 1",
        "[nope]",
        "background = 1",
        "background = \"242424\"",
        "background = \"#24242\"",
        "background = \"#+24242\"",
        "background = \"#2424242\"",
        "background = \"#gggggg\"",
        "background = \"#ééé\"",
        "scale = \"Fit\"",
        "scale = true",
        "viewer.checkerboard = 1",
        "viewer.slideshow_delay = 0",
        "viewer.slideshow_delay = 86401",
        "font = 1",
        "font.family = \"\"",
        "font.family = \"a\\u0000\"",
        "font.family = 1",
        "font.size = 3",
        "font.size = 201",
        "font.size = -14",
        "font.size = 1e300",
        "font.size = \"14\"",
        "font.nope = 1",
        "bar = []",
        "bar.visible = 0",
        "bar.position = \"left\"",
        "bar.position = 1",
        "bar.left = \"mode\"",
        "bar.colors = \"#000000\"",
        "bar.colors.background = \"red\"",
        "bar.colors.nope = { fg = \"#000000\" }",
        "bar.colors.mode = \"#000000\"",
        "bar.colors.mode.fg = 0",
        "bar.colors.mode.nope = 0",
        "bar.nope = 0",
        "thumbnails.size = 15",
        "thumbnails.size = 1025",
        "thumbnails.size = 4294967424",
        "thumbnails.size = 128.0",
        "thumbnails.cache_limit = -1",
        "thumbnails.cache_limit = 1048577",
        "thumbnails.memory_limit = 9223372036854775807",
        "thumbnails.background = \"all\"",
        "thumbnails.background = false",
        "thumbnails.nope = 0",
        "keys = 1",
        "keys.timeout = -1",
        "keys.timeout = 600001",
        "keys.timeout = 1.5",
        "keys.slideshow = {}",
        "keys.viewer = \"q\"",
        "keys.viewer.q = 1",
        "keys.viewer.q = \"nope\"",
        "keys.viewer.\"\" = \"quit\"",
        "keys.viewer.\"<C-\" = \"quit\"",
        "keys.viewer.\"<\\u001b>\" = \"quit\"",
        "keys.viewer.x = \"exec 'a\"",
    ] {
        let (config, warnings) = Config::parse(line);
        assert_eq!(warnings.len(), 1, "{line}: {warnings:?}");
        assert!(warnings[0].pos.is_some(), "{line}");
        assert!(!warnings[0].message.contains(char::is_control), "{line}");
        assert_default_settings(&config);
        assert_eq!(bound(&config, Mode::Viewer, "q"), Some(&Action::Quit));
    }
}

#[test]
fn warns_and_carries_on() {
    let (config, warnings) = Config::parse(
        "scale = 1\n[bar]\nleft = [\"name\", \"nope\", 2]\n  nope = 1\nposition = \"top\"",
    );
    assert_eq!(config.scale, ScaleMode::Fit);
    assert_eq!(config.bar.left, [Module::Name]);
    assert_eq!(config.bar.position, Position::Top);
    let shown: Vec<String> = warnings.iter().map(Warning::to_string).collect();
    assert_eq!(
        shown,
        [
            "1:9: \"scale\" must be a string",
            "3:17: unknown module \"nope\"",
            "3:25: a module name must be a string",
            "4:3: unknown key \"nope\"",
        ]
    );
}

#[test]
fn repeated_modules_are_skipped() {
    let (config, warnings) =
        Config::parse("[bar]\nleft = [\"name\", \"name\"]\nright = [\"name\"]");
    assert_eq!(config.bar.left, [Module::Name]);
    assert_eq!(config.bar.right, [Module::Name]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].pos.is_some());
}

#[test]
fn syntax_error_gives_all_defaults() {
    for text in [
        "scale = \"fill\"\n[bar",
        "scale = \"fill\"\nscale = \"fill\"",
        "[[keys]]",
        "a = \"",
        "= 1",
        "\0",
        &format!("a = {}", "[".repeat(100_000)),
    ] {
        let (config, warnings) = Config::parse(text);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].pos.is_some());
        assert_default_settings(&config);
        assert_no_exec(&config);
    }
}

fn assert_no_exec(config: &Config) {
    assert!(config.exec_disabled);
    for mode in [Mode::Viewer, Mode::Gallery] {
        assert_eq!(bound(config, mode, "X"), None);
        assert!(bound(config, mode, "q").is_some());
    }
}

#[test]
fn unreadable_bindings_lose_exec() {
    for text in [
        "[keys.viewer]\nX = \"nonsense\"",
        "[keys.viewer]\n\"<Foo>\" = \"none\"",
        "[keys.gallery]\nX = 3",
        "[keys.viewr]\nX = \"none\"",
        "[key.viewer]\nX = \"none\"",
        "[keys]\ntimeout = \"x\"",
        "keys = 1",
    ] {
        let (config, warnings) = Config::parse(text);
        assert!(!warnings.is_empty(), "{text}");
        assert_no_exec(&config);
    }
    // Not even one from the file itself, wherever the fault is.
    let (config, _) = Config::parse("[keys.viewer]\nX = \"exec true {file}\"\nY = \"x\"");
    assert_no_exec(&config);
}

#[test]
fn only_faulty_bindings_lose_exec() {
    let default = Config::default();
    assert!(bound(&default, Mode::Viewer, "X").is_some());
    let (config, warnings) = Config::parse("nonsense = 1");
    assert_eq!(warnings.len(), 1);
    assert_eq!(config, default);
    // A directory cannot be read as a file.
    let (config, warnings) = Config::load_from(&env::temp_dir());
    assert_eq!(warnings.len(), 1);
    assert_no_exec(&config);
}

#[test]
fn loads_files() {
    let dir = env::temp_dir().join(format!("rivvc-config-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).unwrap();
    let path = dir.join("config.toml");

    let (config, warnings) = Config::load_from(&path);
    assert_eq!(warnings, []);
    assert_default_settings(&config);

    fs::write(&path, "scale = \"fill\"\nnope = 1").unwrap();
    let (config, warnings) = Config::load_from(&path);
    assert_eq!(config.scale, ScaleMode::Fill);
    assert_eq!(
        warnings[0].to_string(),
        format!("{}:2:1: unknown key \"nope\"", path.display())
    );

    let failure = |path: &Path| {
        let (config, warnings) = Config::load_from(path);
        assert_default_settings(&config);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].path.as_deref(), Some(path));
        assert_eq!(warnings[0].pos, None);
        warnings[0].message.clone()
    };

    let mut data = b"scale = \"fill\"\n#".to_vec();
    data.resize(MAX_FILE_SIZE as usize, b'x');
    fs::write(&path, &data).unwrap();
    assert_eq!(Config::load_from(&path).1, []);
    data.push(b'x');
    fs::write(&path, &data).unwrap();
    assert!(failure(&path).contains("1 MiB"));

    fs::write(&path, b"scale = \"fill\"\n# \xff").unwrap();
    assert!(failure(&path).contains("UTF-8"));

    assert!(failure(&dir).contains("regular file"));
    let fifo = dir.join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(failure(&fifo).contains("regular file"));

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn finds_the_file() {
    let path = |xdg: Option<&str>, home: Option<&str>| {
        config_path(xdg.map(Into::into), home.map(Into::into))
    };
    let xdg = Some(PathBuf::from("/x/rivvc/config.toml"));
    let home = Some(PathBuf::from("/h/.config/rivvc/config.toml"));
    assert_eq!(path(Some("/x"), Some("/h")), xdg);
    assert_eq!(path(None, Some("/h")), home);
    assert_eq!(path(Some(""), Some("/h")), home);
    assert_eq!(path(Some("relative"), Some("/h")), home);
    assert_eq!(path(None, Some("")), None);
    assert_eq!(path(None, None), None);
}

#[test]
fn the_example_file_spells_out_the_defaults() {
    let text = include_str!("../../config.example.toml");
    let (config, warnings) = Config::parse(text);
    assert_eq!(warnings, []);
    assert_eq!(config, Config::default());
    // Equal to the defaults would also hold with bindings left out.
    let root = crate::toml::parse(text).unwrap();
    let Some(Data::Table(keys)) = root.get("keys").map(|v| &v.data) else {
        panic!("no [keys]");
    };
    for (mode, count) in [("viewer", 65), ("gallery", 52)] {
        let Some(Data::Table(table)) = keys.get(mode).map(|v| &v.data) else {
            panic!("no [keys.{mode}]");
        };
        assert_eq!(table.iter().count(), count, "{mode}");
    }
}
