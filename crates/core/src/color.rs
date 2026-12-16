pub fn hash_name(name: &str) -> u16 {
    let mut hash: i32 = 0;
    for code_unit in name.encode_utf16() {
        hash = hash.wrapping_shl(5).wrapping_sub(hash).wrapping_add(code_unit as i32);
    }
    hash.rem_euclid(360) as u16
}

pub fn hash_id_to_hue(id: u64) -> u16 {
    ((id.wrapping_mul(2654435761) >> 16) % 360) as u16
}

pub fn hue_for_extension(extension: &str) -> u16 {
    // The type's top level is what comes before the `/`: `mime_guess`'s table writes it in lower
    // case, as `Mime::type_` gives it, without making a `Mime` of it.
    let mime = mime_guess::from_ext(extension)
        .first_raw()
        .unwrap_or("application/octet-stream");
    match mime.split_once('/').map_or(mime, |(top_level, _)| top_level) {
        "video" => 220,
        "audio" => 280,
        "image" => 130,
        "text" => 55,
        "font" => 310,
        "application" => 5,
        _ => hash_name(extension),
    }
}

/// The extension of the file `name` that its colour goes by: what follows its last dot, if that
/// is 1 to 10 bytes long. A longer one is no type's (a hash, a date, a version).
pub fn extension(name: &str) -> Option<&str> {
    name.rsplit_once('.')
        .map(|(_, extension)| extension)
        .filter(|extension| !extension.is_empty() && extension.len() <= 10)
}

/// The hue a file named `name` is drawn in by type: its [`extension`]'s, or 0 without one.
pub fn file_hue(name: &str) -> u16 {
    extension(name).map_or(0, hue_for_extension)
}

/// The hue Age mode gives what it can't place between oldest and newest: yellow, midway.
pub const UNDATED_HUE: u16 = 60;

pub fn age_hue(mtime: i64, min_time: i64, max_time: i64) -> u16 {
    if max_time <= min_time || mtime <= 0 {
        return UNDATED_HUE;
    }
    // Clamp: during a streaming scan the range can still be growing, so an mtime above the
    // current max would otherwise push the hue past the intended 0..=120 band.
    let ratio = (((mtime - min_time) as f64) / ((max_time - min_time) as f64)).clamp(0.0, 1.0);
    (ratio * 120.0) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_name_known_values() {
        assert_eq!(hash_name("hello"), 322);
        assert_eq!(hash_name("world"), 162);
        assert_eq!(hash_name(""), 0);
    }

    #[test]
    fn hash_name_in_range() {
        for name in ["hello", "world", "", "a", "long_file_name.tar.gz", "日本語"] {
            let h = hash_name(name);
            assert!(h < 360, "hash_name({name:?}) = {h}, expected < 360");
        }
    }

    #[test]
    fn hash_name_different_names_differ() {
        assert_ne!(hash_name("hello"), hash_name("world"));
        assert_ne!(hash_name("foo"), hash_name("bar"));
    }

    #[test]
    fn hash_id_to_hue_known_values() {
        assert_eq!(hash_id_to_hue(0), 0);
        assert_eq!(hash_id_to_hue(42), 145);
    }

    #[test]
    fn hash_id_to_hue_in_range() {
        for id in [0, 1, 100, u64::MAX, u64::MAX / 2] {
            let h = hash_id_to_hue(id);
            assert!(h < 360, "hash_id_to_hue({id}) = {h}, expected < 360");
        }
    }

    #[test]
    fn hue_for_extension_video() {
        assert_eq!(hue_for_extension("mp4"), 220);
        assert_eq!(hue_for_extension("mkv"), 220);
    }

    #[test]
    fn hue_for_extension_audio() {
        assert_eq!(hue_for_extension("mp3"), 280);
        assert_eq!(hue_for_extension("flac"), 280);
    }

    #[test]
    fn hue_for_extension_image() {
        assert_eq!(hue_for_extension("png"), 130);
        assert_eq!(hue_for_extension("jpg"), 130);
    }

    #[test]
    fn hue_for_extension_text() {
        assert_eq!(hue_for_extension("txt"), 55);
        assert_eq!(hue_for_extension("csv"), 55);
    }

    #[test]
    fn hue_for_extension_font() {
        assert_eq!(hue_for_extension("ttf"), 310);
    }

    #[test]
    fn hue_for_extension_woff_as_application() {
        // mime_guess classifies woff as application/font-woff, not font/*
        assert_eq!(hue_for_extension("woff"), 5);
    }

    #[test]
    fn hue_for_extension_application() {
        assert_eq!(hue_for_extension("exe"), 5);
        assert_eq!(hue_for_extension("pdf"), 5);
    }

    #[test]
    fn hue_for_extension_unknown_gets_application() {
        assert_eq!(hue_for_extension("xyzzy_unknown"), 5);
    }

    /// The hue for an extension, as it was worked out from a parsed `Mime` before the top level was
    /// read off `mime_guess`'s string.
    fn hue_from_parsed_mime(extension: &str) -> u16 {
        let mime = mime_guess::from_ext(extension).first_or(mime_guess::mime::APPLICATION_OCTET_STREAM);
        match mime.type_().as_str() {
            "video" => 220,
            "audio" => 280,
            "image" => 130,
            "text" => 55,
            "font" => 310,
            "application" => 5,
            _ => hash_name(extension),
        }
    }

    /// Reading the type off the string colours every kind of extension as the parsed `Mime` did:
    /// one of each top level `mime_guess` knows, a subtype in mixed case, extensions in upper case,
    /// and unknown ones.
    #[test]
    fn hue_for_extension_matches_the_parsed_mime() {
        for extension in [
            "mp4", "MKV", "webm", "mp3", "Flac", "png", "JPG", "svg", "heic", "txt", "rs", "md", "csv", "ttf", "woff",
            "woff2", "otf", "exe", "pdf", "json", "docm", "ps1", "cdx", "dwf", "eml", "dae", "ice", "wrl", "xyzzy", "",
            "bashrc",
        ] {
            assert_eq!(
                hue_for_extension(extension),
                hue_from_parsed_mime(extension),
                "{extension:?}"
            );
        }
        // The top levels outside the bands: each hashes its extension, as before.
        assert_eq!(hue_for_extension("eml"), hash_name("eml"));
        assert_eq!(hue_for_extension("wrl"), hash_name("wrl"));
    }

    #[test]
    fn a_file_is_coloured_by_its_last_extension() {
        assert_eq!(file_hue("movie.mp4"), 220);
        assert_eq!(file_hue("MOVIE.MP4"), 220);
        assert_eq!(file_hue("backup.tar.gz"), hue_for_extension("gz"));
        assert_eq!(file_hue(".bashrc"), 5, "a dotfile's name is its extension");
        for no_type in ["README", "trailing.", "x.0123456789a"] {
            assert_eq!(file_hue(no_type), 0, "{no_type:?}");
        }
        assert_eq!(extension("x.0123456789"), Some("0123456789"), "ten bytes is still one");
    }

    #[test]
    fn age_hue_midpoint() {
        assert_eq!(age_hue(50, 0, 100), 60);
    }

    #[test]
    fn age_hue_at_min() {
        assert_eq!(age_hue(1, 1, 101), 0);
    }

    #[test]
    fn age_hue_at_max() {
        assert_eq!(age_hue(100, 0, 100), 120);
    }

    #[test]
    fn age_hue_degenerate_equal_bounds() {
        assert_eq!(age_hue(50, 50, 50), 60);
    }

    #[test]
    fn age_hue_degenerate_inverted_bounds() {
        assert_eq!(age_hue(50, 100, 0), 60);
    }

    #[test]
    fn age_hue_degenerate_zero_mtime() {
        assert_eq!(age_hue(0, 0, 100), 60);
        assert_eq!(age_hue(-1, 0, 100), 60);
    }
}
