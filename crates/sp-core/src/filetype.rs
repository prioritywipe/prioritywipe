//! File types and the priority order of phase 3.
//!
//! The scan gives every located file a [`FileClass`]: from the extension of its name when the
//! filesystem records one that is known, otherwise from the signature at the start of its content
//! (see [`SIGNATURES`]). The planner overwrites the first bytes of every file class by class in the
//! order of [`FileClass::ALL`], and then extends the overwrite deeper into the files in the same order,
//! so the classes that most often hold personal data are covered first and furthest. Extensions the
//! user names ([`Priority`]) come before every built-in class.

use std::fmt;

/// A group of file types with one priority in phase 3.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum FileClass {
    /// Extensions named by the user; assigned by the planner, never by the scan.
    Custom,
    /// Documents, text, spreadsheets, presentations, mail, databases, keys and source code.
    Documents,
    /// Archives and disk images.
    Archives,
    /// Photos and pictures.
    Images,
    /// Video.
    Videos,
    /// Audio.
    Audio,
    /// Everything else, and files whose type is not known.
    #[default]
    Other,
}

impl FileClass {
    /// Every class in priority order: the first is overwritten first.
    pub const ALL: [FileClass; 7] = [
        Self::Custom,
        Self::Documents,
        Self::Archives,
        Self::Images,
        Self::Videos,
        Self::Audio,
        Self::Other,
    ];

    /// Name of the class as shown to the user.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Custom => "your extensions",
            Self::Documents => "documents",
            Self::Archives => "archives",
            Self::Images => "images",
            Self::Videos => "videos",
            Self::Audio => "audio",
            Self::Other => "other files",
        }
    }

    /// Position in [`FileClass::ALL`]: 0 is overwritten first.
    #[must_use]
    pub fn rank(self) -> usize {
        self as usize
    }

    /// The built-in extensions of the class, lower case, without the dot.
    #[must_use]
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Custom | Self::Other => &[],
            Self::Documents => DOCUMENTS,
            Self::Archives => ARCHIVES,
            Self::Images => IMAGES,
            Self::Videos => VIDEOS,
            Self::Audio => AUDIO,
        }
    }
}

impl fmt::Display for FileClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.title())
    }
}

const DOCUMENTS: &[&str] = &[
    // Office and other documents.
    "doc", "docx", "docm", "dot", "dotx", "odt", "ott", "rtf", "wpd", "pages", "pdf", "xps", "oxps", "epub",
    "mobi", "djvu", "one", "vsd", "vsdx", "pub", "xls", "xlsx", "xlsm", "xlsb", "ods", "numbers", "ppt",
    "pptx", "pptm", "odp", "key", // Text and data.
    "txt", "text", "md", "csv", "tsv", "log", "tex", "json", "xml", "yaml", "yml", "ini", "cfg", "conf",
    "html", "htm", // Mail and contacts.
    "eml", "emlx", "msg", "mbox", "pst", "ost", "nsf", "vcf", "ics", // Databases and accounting.
    "mdb", "accdb", "sqlite", "sqlite3", "db", "dbf", "sdf", "qbw", "qbb", "gnucash",
    // Keys, certificates and password stores.
    "kdbx", "kdb", "pem", "pfx", "p12", "crt", "cer", "der", "gpg", "pgp", "asc", "ovpn", "ppk",
    // Source code and scripts.
    "c", "h", "cpp", "hpp", "cs", "java", "py", "js", "php", "rb", "go", "rs", "swift", "kt", "sql", "sh",
    "ps1", "bat", "cmd", "vbs",
];

const ARCHIVES: &[&str] = &[
    "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "tbz2", "xz", "txz", "zst", "lz", "lzma", "cab", "arj",
    "iso", "img", "vhd", "vhdx", "vmdk", "qcow2", "dmg", "wim", "bak",
];

const IMAGES: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "gif", "bmp", "tif", "tiff", "heic", "heif", "webp", "avif", "jxl", "raw",
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "dng", "orf", "rw2", "raf", "pef", "psd", "ai",
    "svg", "ico", "xcf",
];

const VIDEOS: &[&str] = &[
    "mp4", "m4v", "mov", "qt", "avi", "mkv", "wmv", "asf", "flv", "webm", "mpg", "mpeg", "m2ts", "mts",
    "3gp", "3g2", "vob", "ogv", "rm", "rmvb",
];

const AUDIO: &[&str] = &[
    "mp3", "wav", "flac", "aac", "m4a", "ogg", "oga", "opus", "wma", "aif", "aiff", "amr", "mid", "midi",
    "ape", "alac",
];

/// Extensions of the types whose content can be recovered past their first bytes: ZIP containers (a
/// local header before every member), databases and mail stores (page and record structures throughout),
/// plain text, and media that resynchronize on every frame. Phase 3 covers the whole first extent of such
/// a file before it goes deeper into any other file (docs/02, phase 3).
const WHOLE_EXTENT: &[&str] = &[
    // ZIP containers.
    "docx", "docm", "dotx", "xlsx", "xlsm", "pptx", "pptm", "odt", "ott", "ods", "odp", "epub", "vsdx", "zip",
    // Databases and mail stores.
    "mdb", "accdb", "sqlite", "sqlite3", "db", "dbf", "sdf", "qbw", "qbb", "gnucash", "pst", "ost", "nsf",
    "mbox", // Plain text.
    "txt", "text", "md", "csv", "tsv", "log", "tex", "json", "xml", "yaml", "yml", "ini", "cfg", "conf",
    "html", "htm", "eml", "emlx", "vcf", "ics", "sql", "pem", "asc",
    "ovpn", // Frame-synchronized media.
    "mp3", "mpg", "mpeg", "m2ts", "mts", "vob",
];

/// Type names of [`SIGNATURES`] and [`class_of_content`] that stand for the same kinds of content as
/// [`WHOLE_EXTENT`].
const WHOLE_EXTENT_TYPES: &[&str] = &[
    "Outlook data file (pst, ost)",
    "SQLite database",
    "Access database",
    "OpenPGP armored data",
    "PEM key or certificate",
    "ZIP",
    "Office Open XML or OpenDocument",
    "MPEG program stream",
    "MP3 with ID3 tag",
    "plain text",
];

/// True when a file with the lower-case extension `ext` needs its whole first extent overwritten.
#[must_use]
pub fn needs_whole_extent(ext: &str) -> bool {
    !ext.is_empty() && WHOLE_EXTENT.contains(&ext)
}

/// True when content recognized as the type `name` (from [`class_of_content`]) needs its whole first
/// extent overwritten.
#[must_use]
pub fn type_needs_whole_extent(name: &str) -> bool {
    WHOLE_EXTENT_TYPES.contains(&name)
}

/// The extension of a file name: the text after the last dot, lower case, when it is 1 to 16 ASCII
/// letters, digits or underscores and the name is not just a leading dot. Empty otherwise.
#[must_use]
pub fn extension(name: &str) -> String {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return String::new();
    };
    if stem.is_empty()
        || ext.is_empty()
        || ext.len() > 16
        || !ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return String::new();
    }
    ext.to_ascii_lowercase()
}

/// The built-in class of a lower-case extension, when it is known.
#[must_use]
pub fn class_of_extension(ext: &str) -> Option<FileClass> {
    if ext.is_empty() {
        return None;
    }
    FileClass::ALL.into_iter().find(|c| c.extensions().contains(&ext))
}

/// A signature: `magic` at byte `offset` of a file's content marks a type of `class`.
#[derive(Debug, Clone, Copy)]
pub struct Signature {
    /// The class the signature stands for.
    pub class: FileClass,
    /// The type, as shown to the user.
    pub name: &'static str,
    /// Byte offset of the magic from the start of the content.
    pub offset: usize,
    /// The bytes that must be there.
    pub magic: &'static [u8],
}

const fn sig(class: FileClass, name: &'static str, offset: usize, magic: &'static [u8]) -> Signature {
    Signature {
        class,
        name,
        offset,
        magic,
    }
}

/// The signatures the scan recognizes in the first bytes of a file whose name gives no known type, in
/// the order they are tried. ZIP containers are refined by [`class_of_content`]: Office Open XML and
/// OpenDocument files are documents. Plain text is recognized separately, as content without control
/// characters.
pub const SIGNATURES: &[Signature] = &[
    sig(FileClass::Documents, "PDF", 0, b"%PDF-"),
    sig(
        FileClass::Documents,
        "OLE compound file (doc, xls, ppt, msg)",
        0,
        &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1],
    ),
    sig(FileClass::Documents, "RTF", 0, b"{\\rtf"),
    sig(FileClass::Documents, "Outlook data file (pst, ost)", 0, b"!BDN"),
    sig(FileClass::Documents, "SQLite database", 0, b"SQLite format 3\0"),
    sig(
        FileClass::Documents,
        "KeePass database",
        0,
        &[0x03, 0xD9, 0xA2, 0x9A],
    ),
    sig(FileClass::Documents, "OpenPGP armored data", 0, b"-----BEGIN PGP"),
    sig(FileClass::Documents, "PEM key or certificate", 0, b"-----BEGIN "),
    sig(FileClass::Documents, "Access database", 4, b"Standard Jet DB"),
    sig(FileClass::Documents, "Access database", 4, b"Standard ACE DB"),
    sig(FileClass::Archives, "ZIP", 0, b"PK\x03\x04"),
    sig(FileClass::Archives, "RAR", 0, b"Rar!\x1A\x07"),
    sig(
        FileClass::Archives,
        "7-Zip",
        0,
        &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C],
    ),
    sig(FileClass::Archives, "gzip", 0, &[0x1F, 0x8B, 0x08]),
    sig(FileClass::Archives, "bzip2", 0, b"BZh"),
    sig(
        FileClass::Archives,
        "xz",
        0,
        &[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00],
    ),
    sig(FileClass::Archives, "Zstandard", 0, &[0x28, 0xB5, 0x2F, 0xFD]),
    sig(FileClass::Archives, "Microsoft Cabinet", 0, b"MSCF"),
    sig(FileClass::Archives, "tar", 257, b"ustar"),
    sig(FileClass::Archives, "VHDX", 0, b"vhdxfile"),
    sig(FileClass::Archives, "VMDK", 0, b"KDMV"),
    sig(FileClass::Archives, "QCOW", 0, &[0x51, 0x46, 0x49, 0xFB]),
    sig(FileClass::Archives, "Windows imaging (wim)", 0, b"MSWIM\0\0\0"),
    sig(FileClass::Images, "JPEG", 0, &[0xFF, 0xD8, 0xFF]),
    sig(
        FileClass::Images,
        "PNG",
        0,
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
    ),
    sig(FileClass::Images, "GIF", 0, b"GIF8"),
    sig(FileClass::Images, "TIFF or camera raw", 0, b"II*\0"),
    sig(FileClass::Images, "TIFF or camera raw", 0, b"MM\0*"),
    sig(FileClass::Images, "WebP", 8, b"WEBP"),
    sig(FileClass::Images, "HEIF", 4, b"ftypheic"),
    sig(FileClass::Images, "HEIF", 4, b"ftypheix"),
    sig(FileClass::Images, "HEIF", 4, b"ftypmif1"),
    sig(FileClass::Images, "AVIF", 4, b"ftypavif"),
    sig(FileClass::Images, "Photoshop", 0, b"8BPS"),
    sig(FileClass::Images, "Canon raw", 4, b"ftypcrx "),
    sig(FileClass::Audio, "MPEG-4 audio", 4, b"ftypM4A"),
    sig(FileClass::Videos, "MPEG-4 or QuickTime video", 4, b"ftyp"),
    sig(
        FileClass::Videos,
        "Matroska or WebM",
        0,
        &[0x1A, 0x45, 0xDF, 0xA3],
    ),
    sig(FileClass::Videos, "AVI", 8, b"AVI "),
    sig(
        FileClass::Videos,
        "Windows Media (asf, wmv, wma)",
        0,
        &[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11],
    ),
    sig(
        FileClass::Videos,
        "MPEG program stream",
        0,
        &[0x00, 0x00, 0x01, 0xBA],
    ),
    sig(FileClass::Videos, "Flash video", 0, b"FLV\x01"),
    sig(FileClass::Audio, "MP3 with ID3 tag", 0, b"ID3"),
    sig(FileClass::Audio, "FLAC", 0, b"fLaC"),
    sig(FileClass::Audio, "Ogg", 0, b"OggS"),
    sig(FileClass::Audio, "WAVE", 8, b"WAVE"),
    sig(FileClass::Audio, "AIFF", 8, b"AIFF"),
];

/// Markers inside the first bytes of a ZIP container that make it an Office Open XML or OpenDocument
/// file rather than an archive.
const ZIP_DOCUMENT_MARKERS: &[&[u8]] = &[
    b"[Content_Types].xml",
    b"word/",
    b"xl/",
    b"ppt/",
    b"mimetypeapplication/vnd.oasis.opendocument",
    b"mimetypeapplication/epub",
];

/// Shortest content recognized as plain text.
const MIN_TEXT_BYTES: usize = 16;

/// The class and type name of a file from the first bytes of its content, or `None` when no signature
/// matches. `head` holds at least the first sector; zero padding past the content is ignored for the
/// text check.
#[must_use]
pub fn class_of_content(head: &[u8]) -> Option<(FileClass, &'static str)> {
    for s in SIGNATURES {
        if head.get(s.offset..s.offset + s.magic.len()) != Some(s.magic) {
            continue;
        }
        if s.name == "ZIP" && ZIP_DOCUMENT_MARKERS.iter().any(|m| contains(head, m)) {
            return Some((FileClass::Documents, "Office Open XML or OpenDocument"));
        }
        return Some((s.class, s.name));
    }
    let text = match head.iter().position(|&b| b == 0) {
        Some(end) if head[end..].iter().all(|&b| b == 0) => &head[..end],
        Some(_) => return None,
        None => head,
    };
    let printable = |b: u8| b >= 0x20 || matches!(b, b'\t' | b'\n' | b'\r' | 0x0C);
    if text.len() >= MIN_TEXT_BYTES && text.iter().all(|&b| printable(b) && b != 0x7F) {
        return Some((FileClass::Documents, "plain text"));
    }
    None
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The user's priority settings for phase 3: extensions to overwrite before every built-in class.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Priority {
    /// Lower-case extensions without the dot, in the order given, without duplicates.
    pub custom: Vec<String>,
}

/// An extension the user typed that cannot be one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a file extension: use 1 to 16 letters, digits or underscores, like pst or .kdbx")]
pub struct BadExtension(pub String);

impl Priority {
    /// Parse a list of extensions separated by commas, semicolons or spaces; each may be written as
    /// `pst`, `.pst` or `*.pst`.
    ///
    /// # Errors
    /// [`BadExtension`] for an entry that is not 1 to 16 ASCII letters, digits or underscores.
    pub fn parse(list: &str) -> Result<Self, BadExtension> {
        let mut custom: Vec<String> = Vec::new();
        for raw in list.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
            if raw.is_empty() {
                continue;
            }
            let ext = raw.trim_start_matches('*').trim_start_matches('.');
            if ext.is_empty()
                || ext.len() > 16
                || !ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(BadExtension(raw.to_owned()));
            }
            let ext = ext.to_ascii_lowercase();
            if !custom.contains(&ext) {
                custom.push(ext);
            }
        }
        Ok(Self { custom })
    }

    /// The class a file with extension `ext` and scanned class `scanned` gets in phase 3.
    #[must_use]
    pub fn class_of(&self, ext: &str, scanned: FileClass) -> FileClass {
        if !ext.is_empty() && self.custom.iter().any(|c| c == ext) {
            FileClass::Custom
        } else {
            scanned
        }
    }

    /// The custom extensions as `.a, .b`, or an empty string.
    #[must_use]
    pub fn display(&self) -> String {
        self.custom
            .iter()
            .map(|e| format!(".{e}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_are_lower_case_suffixes() {
        assert_eq!(extension("Report.DOCX"), "docx");
        assert_eq!(extension("archive.tar.gz"), "gz");
        assert_eq!(extension(".bashrc"), "");
        assert_eq!(extension("README"), "");
        assert_eq!(extension("odd.name."), "");
        assert_eq!(extension("a.b c"), "");
        assert_eq!(class_of_extension("docx"), Some(FileClass::Documents));
        assert_eq!(class_of_extension("txt"), Some(FileClass::Documents));
        assert_eq!(class_of_extension("7z"), Some(FileClass::Archives));
        assert_eq!(class_of_extension("jpg"), Some(FileClass::Images));
        assert_eq!(class_of_extension("mkv"), Some(FileClass::Videos));
        assert_eq!(class_of_extension("flac"), Some(FileClass::Audio));
        assert_eq!(class_of_extension("exe"), None);
        assert_eq!(class_of_extension(""), None);
    }

    #[test]
    fn every_extension_belongs_to_one_class() {
        let mut seen = std::collections::HashSet::new();
        for class in FileClass::ALL {
            for ext in class.extensions() {
                assert!(seen.insert(*ext), "{ext} listed twice");
                assert_eq!(extension(&format!("x.{ext}")), *ext);
            }
        }
    }

    #[test]
    fn whole_extent_types_are_known_types() {
        for ext in WHOLE_EXTENT {
            assert!(class_of_extension(ext).is_some(), "{ext} has no class");
            assert!(needs_whole_extent(ext));
        }
        assert!(!needs_whole_extent("jpg"));
        assert!(!needs_whole_extent("pdf"));
        assert!(!needs_whole_extent(""));
        for name in WHOLE_EXTENT_TYPES {
            let known = *name == "plain text"
                || *name == "Office Open XML or OpenDocument"
                || SIGNATURES.iter().any(|s| s.name == *name);
            assert!(known, "{name} is not a type name of the scan");
        }
        let text = class_of_content(
            b"name,amount
1,2
3,4
5,6
",
        )
        .expect("text");
        assert!(type_needs_whole_extent(text.1));
        let png = class_of_content(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).expect("png");
        assert!(!type_needs_whole_extent(png.1));
    }

    #[test]
    fn signatures_identify_content() {
        let mut sector = vec![0u8; 512];
        let mut at = |magic: &[u8], offset: usize| {
            sector.fill(0);
            sector[offset..offset + magic.len()].copy_from_slice(magic);
            class_of_content(&sector)
        };
        assert_eq!(at(b"%PDF-1.7", 0), Some((FileClass::Documents, "PDF")));
        assert_eq!(
            at(&[0xFF, 0xD8, 0xFF, 0xE0], 0).map(|c| c.0),
            Some(FileClass::Images)
        );
        assert_eq!(at(b"Rar!\x1A\x07\x01", 0).map(|c| c.0), Some(FileClass::Archives));
        assert_eq!(at(b"ustar", 257).map(|c| c.0), Some(FileClass::Archives));
        assert_eq!(at(b"\0\0\0\x18ftypmp42", 0).map(|c| c.0), Some(FileClass::Videos));
        assert_eq!(at(b"\0\0\0\x18ftypM4A ", 0).map(|c| c.0), Some(FileClass::Audio));
        assert_eq!(at(b"\0\0\0\x18ftypheic", 0).map(|c| c.0), Some(FileClass::Images));
        assert_eq!(
            at(b"PK\x03\x04plain.bin", 0).map(|c| c.0),
            Some(FileClass::Archives)
        );
        assert_eq!(
            at(b"PK\x03\x04\x14\0\0\0\0\0[Content_Types].xml", 0).map(|c| c.0),
            Some(FileClass::Documents)
        );
        assert_eq!(
            at(b"Name;Amount\r\nAlice;10\r\nBob;20\r\n", 0),
            Some((FileClass::Documents, "plain text"))
        );
        assert_eq!(at(b"short", 0), None);
        assert_eq!(at(b"MZ\x90\0\x03\0\0\0\x04", 0), None);
        assert_eq!(
            class_of_content(&[0x41; 64]),
            Some((FileClass::Documents, "plain text"))
        );
        assert_eq!(class_of_content(&[0u8; 512]), None);
    }

    #[test]
    fn priority_parses_user_lists() {
        let p = Priority::parse("*.PST, .kdbx;dwg  dwg").expect("valid");
        assert_eq!(p.custom, ["pst", "kdbx", "dwg"]);
        assert_eq!(p.display(), ".pst, .kdbx, .dwg");
        assert_eq!(p.class_of("dwg", FileClass::Other), FileClass::Custom);
        assert_eq!(p.class_of("pdf", FileClass::Documents), FileClass::Documents);
        assert_eq!(p.class_of("", FileClass::Other), FileClass::Other);
        assert_eq!(Priority::parse("").expect("empty").custom.len(), 0);
        assert!(Priority::parse("a/b").is_err());
        assert!(Priority::parse("*.").is_err());
    }
}
