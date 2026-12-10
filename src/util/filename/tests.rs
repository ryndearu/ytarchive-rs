use super::*;

fn vals(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
}

const WIN: NameStyle = NameStyle { lookalike: false, windows: true };
const WIN_LOOK: NameStyle = NameStyle { lookalike: true, windows: true };
const MIN: NameStyle = NameStyle { lookalike: false, windows: false };
const MIN_LOOK: NameStyle = NameStyle { lookalike: true, windows: false };

#[test]
fn sterilize_windows() {
    assert_eq!(sterilize_filename(r#"a<b>c:d"e/f\g|h?i*j"#, WIN), "a_b_c_d_e_f_g_h_i_j");
    assert_eq!(sterilize_filename("a/b?", WIN_LOOK), "a⧸b？");
    assert_eq!(sterilize_filename("日本語 ok", WIN), "日本語 ok");
    assert_eq!(sterilize_filename("a\tb\nc", WIN_LOOK), "a_b_c");
}

#[test]
fn sterilize_minimal() {
    // Only the path separator (and NUL) is replaced.
    assert_eq!(sterilize_filename("a<b>:\"|?*\tc", MIN), "a<b>:\"|?*\tc");
    assert_eq!(sterilize_filename("a/b\0c", MIN), "a_b_c");
    assert_eq!(sterilize_filename("a/b", MIN_LOOK), "a⧸b");
    let backslash = if cfg!(windows) { "a_b" } else { r"a\b" };
    assert_eq!(sterilize_filename(r"a\b", MIN), backslash);
}

#[test]
fn portable_names() {
    assert_eq!(portable_file_name("normal title"), "normal title");
    assert_eq!(portable_file_name("ends with dot."), "ends with dot_");
    assert_eq!(portable_file_name("dots.. "), "dots___");
    assert_eq!(portable_file_name("CON"), "_CON");
    assert_eq!(portable_file_name("nul.txt"), "_nul.txt");
    assert_eq!(portable_file_name("Com1"), "_Com1");
    assert_eq!(portable_file_name("CONSOLE"), "CONSOLE");
    assert_eq!(portable_file_name("LPT10"), "LPT10");
    assert_eq!(portable_file_name("conin$"), "_conin$");
    assert_eq!(portable_file_name("COM¹.ts"), "_COM¹.ts");
}

#[test]
fn python_map() {
    let values = vals(&[("title", "T"), ("id", "abc")]);
    assert_eq!(format_python_map("%(title)s-%(ID)s", &values).unwrap(), "T-abc");
    assert_eq!(format_python_map("no keys", &values).unwrap(), "no keys");
    assert!(format_python_map("%(nope)s", &values).is_err());
}

#[test]
fn python_map_does_not_reexpand_values() {
    let values = vals(&[("title", "%(title)s %(id)s"), ("id", "abc")]);
    assert_eq!(format_python_map("%(title)s", &values).unwrap(), "%(title)s %(id)s");
}

#[test]
fn filename_blacklist_and_sanitize() {
    let values = vals(&[("title", "a/b"), ("id", "x"), ("description", "secret")]);
    assert_eq!(format_filename("%(title)s-%(id)s%(description)s", &values, WIN, None).unwrap(), "a_b-x");
    // Directory separators in the template itself are kept.
    assert_eq!(format_filename("dir/%(id)s", &values, MIN, None).unwrap(), "dir/x");
    // A separator inside a value is always replaced.
    assert_eq!(format_filename("%(title)s", &values, MIN, None).unwrap(), "a_b");
}

#[test]
fn filename_truncates_long_title() {
    let title = "あ".repeat(200); // 600 bytes
    let values = vals(&[("title", &title), ("id", "abcdefghijk")]);
    let out = format_filename("out/%(title)s [%(id)s]", &values, WIN, None).unwrap();
    let base = Path::new(&out).file_name().unwrap().to_str().unwrap();
    assert!(base.len() <= MAX_FILENAME_LEN, "{}", base.len());
    assert!(base.len() + ".f315.frag1234567.ts".len() <= 255);
    assert!(base.len() + ".f315.sqlite-wal".len() <= 255);
    assert!(base.ends_with(" [abcdefghijk]"));

    let values = vals(&[("title", &title)]);
    let out = format_filename("%(title)s %(title)s", &values, MIN, None).unwrap();
    assert!(out.len() <= MAX_FILENAME_LEN, "{}", out.len());
}

#[test]
fn filename_fits_windows_path_room() {
    // Fits in 243 bytes but not 100 units; emoji are 2 units each.
    let values = vals(&[("title", &"a".repeat(200)), ("id", "abcdefghijk")]);
    let out = format_filename("%(title)s [%(id)s]", &values, WIN, Some(100)).unwrap();
    assert_eq!(out.encode_utf16().count(), 100);
    assert!(out.ends_with(" [abcdefghijk]"));

    let values = vals(&[("title", &"🎄".repeat(50))]);
    let out = format_filename("%(title)s", &values, WIN, Some(51)).unwrap();
    assert_eq!(out.encode_utf16().count(), 50, "a surrogate pair is never split");
    // Short names are left alone.
    let values = vals(&[("title", "short")]);
    assert_eq!(format_filename("%(title)s", &values, WIN, Some(100)).unwrap(), "short");
}
