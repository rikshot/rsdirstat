//! The wire protocol between the rsdirstat server and its WebAssembly page: the messages each sends
//! over the WebSocket (`ServerMessage`, `ClientMessage`), the `/volumes` list (`VolumeInfo`), and how
//! they are encoded. One crate for both sides, so the page in the binary always speaks the server's
//! version of it, and a change to a message can't leave one side behind.
//!
//! A message is postcard, deflated when that makes it smaller, with a flag byte after it to say
//! which. The page and the server agree on the rest: what the treemap's rects are, how high a
//! folder's header is, how sizes are shown, and the limits on what each will take from the other.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreadcrumbEntry {
    pub id: u64,
    pub name: String,
}

/// What a laid-out rect stands for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RectKind {
    /// A folder drawn with its contents inside, below a header strip of
    /// [`LayoutRect::header_height`].
    Container,
    /// A folder drawn as one block: at the depth limit, or too small to open.
    #[default]
    Dir,
    File,
    /// One folder's files that are too small to draw on their own, summed into one block.
    OtherFiles,
}

impl RectKind {
    /// A folder, drawn open or as one block.
    pub fn is_dir(self) -> bool {
        matches!(self, Self::Container | Self::Dir)
    }

    pub fn is_container(self) -> bool {
        self == Self::Container
    }
}

/// One rect of a treemap layout, in canvas pixels. Geometry is f32: a canvas is at most a few
/// thousand pixels across, so it is exact to well under a pixel, and half the size of f64 on the
/// wire.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LayoutRect {
    /// A folder's node id. 0 for a file or "(other files)" block: those are identified by
    /// `parent_id` and `name`, which are sent anyway, and a random id per file would cost ~9
    /// poorly-compressible bytes each.
    pub id: u64,
    pub parent_id: u64,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub name: String,
    pub hue: u16,
    pub size: u64,
    pub depth: u8,
    pub kind: RectKind,
    pub mtime: i64,
}

impl LayoutRect {
    /// Height of the header strip above a container's contents (0 for any other rect). The layout
    /// engine and the client both compute it, so it isn't sent.
    pub fn header_height(&self) -> f32 {
        if self.kind.is_container() {
            header_height(self.w, self.h)
        } else {
            0.0
        }
    }
}

/// Height of the header strip above a container of `width` × `height`: 15% of the height, at most
/// 18px, and none when the result would be under 12px or the container is small.
fn header_height(width: f32, height: f32) -> f32 {
    const MAX_HEADER: f32 = 18.0;
    if width > 60.0 && height > 30.0 {
        let header = (height * 0.15).floor().min(MAX_HEADER);
        if header >= 12.0 {
            return header;
        }
    }
    0.0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayoutPayload {
    pub root_size: u64,
    pub dir_count: u32,
    pub scan_done: bool,
    /// The scan left out folders it couldn't read (it stalled on a stuck one, or a read failed), so
    /// the tree is missing whatever was in them. Only once `scan_done`.
    pub partial: bool,
    /// How long the scan has been running, or took once done, in milliseconds. From the server, so a
    /// tab that joins mid-scan, or after it, shows the scan's own time.
    pub scan_ms: u32,
    /// The server's path separator, for showing the paths of what's in the view: the page can't
    /// tell it from a root like `projects`.
    pub separator: char,
    pub breadcrumb: Vec<BreadcrumbEntry>,
    pub rects: Vec<LayoutRect>,
}

/// Default number of treemap levels shown (the frontend's `#depth` select starts on it too).
pub const DEFAULT_DEPTH: u8 = 6;
/// Highest selectable depth; `SetDepth` is clamped to `1..=MAX_DEPTH`.
pub const MAX_DEPTH: u8 = 10;
/// Largest viewport side the server lays out, in CSS pixels: past any real display.
pub const MAX_VIEWPORT: f32 = 16_384.0;
/// Smallest side, in CSS pixels, of a rect the page draws: the layout leaves smaller ones out rather
/// than send what won't be seen.
pub const MIN_DRAWN_SIDE: f64 = 1.0;
/// What the treemap colours rects by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorMode {
    /// By file type; a folder drawn as one block by its name.
    #[default]
    Type,
    /// By modification time, from red (oldest) to green (newest).
    Age,
}

/// `bytes` for people to read, in binary units to three significant figures: "512 B", "1.00 KiB",
/// "15.0 KiB", "500 KiB". The page and `rsdirstat-cli` both show sizes this way.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    // By the value as it will be rounded: 1023.7 KiB is "1.00 MiB", not "1024 KiB", and 9.996 KiB
    // is "10.0 KiB", not "10.00 KiB".
    while value.round() >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let decimals = if (value * 100.0).round() < 1000.0 {
        2
    } else if (value * 10.0).round() < 1000.0 {
        1
    } else {
        0
    };
    format!("{value:.decimals$} {}", UNITS[unit])
}

/// A mounted volume, as the `/volumes` endpoint lists them (`encode_list`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub name: String,
    pub mount_point: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub fs_type: String,
}

impl VolumeInfo {
    /// `used_bytes` is `total - free`, saturating in case a filesystem reports more free than total.
    pub fn new(name: String, mount_point: String, total_bytes: u64, free_bytes: u64, fs_type: String) -> Self {
        Self {
            name,
            mount_point,
            total_bytes,
            used_bytes: total_bytes.saturating_sub(free_bytes),
            fs_type,
        }
    }

    /// The `/volumes` response: `volumes` in the same encoding as the WebSocket messages.
    pub fn encode_list(volumes: &[VolumeInfo]) -> Vec<u8> {
        encode(volumes)
    }

    pub fn decode_list(data: &[u8]) -> Option<Vec<VolumeInfo>> {
        decode(data, MAX_DECOMPRESSED)
    }
}

/// Server → client WebSocket messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    /// A new scan replaced the tree: the page clears its treemap. Comes before the scan's first
    /// layout.
    ScanStart,
    Layout(LayoutPayload),
    /// No path to scan: the page shows the volume picker.
    PickerMode,
    /// A path is set, and the scan waits for the page's Start button (`--wait`).
    AwaitingStart,
}

impl ServerMessage {
    pub fn encode(&self) -> Vec<u8> {
        encode(self)
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        decode(data, MAX_DECOMPRESSED)
    }
}

/// Client → server WebSocket messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMessage {
    Viewport {
        width: f32,
        height: f32,
    },
    Navigate {
        id: u64,
    },
    RevealDir {
        id: u64,
    },
    RevealFile {
        dir_id: u64,
        name: String,
    },
    Rescan,
    SetDepth {
        depth: u8,
    },
    ColorMode {
        mode: ColorMode,
    },
    /// Show only the files with one of `extensions` (any, if empty), at least `min_size` bytes, and
    /// `name_pattern` in their names (any, if empty).
    Filter {
        extensions: Vec<Box<str>>,
        min_size: u64,
        name_pattern: String,
    },
    ScanPath {
        path: String,
    },
    /// How long, in milliseconds, the page spent on the layouts it just drew: handling each as it
    /// came in, and drawing the last. Sent after drawing them, so that while a scan streams in the
    /// server can send the tab no more layouts than it has time for.
    Drawn {
        ms: u32,
    },
}

impl ClientMessage {
    pub fn encode(&self) -> Vec<u8> {
        encode(self)
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut msg: ClientMessage = decode(data, MAX_CLIENT_DECOMPRESSED)?;
        msg.normalize();
        Some(msg)
    }

    /// Canonicalize incoming values regardless of what a client sent: clamp the depth to its valid
    /// range, and take extensions without the spaces around them or the dot (or `*.`) people often
    /// type before them.
    fn normalize(&mut self) {
        match self {
            ClientMessage::Viewport { width, height } => {
                // A treemap the size of a NaN, or of a million pixels (where every file would be a
                // rect), is never what a page meant; 0 lays out nothing.
                for side in [width, height] {
                    *side = if side.is_finite() {
                        side.clamp(0.0, MAX_VIEWPORT)
                    } else {
                        0.0
                    };
                }
            }
            ClientMessage::SetDepth { depth } => *depth = (*depth).clamp(1, MAX_DEPTH),
            ClientMessage::Filter { extensions, .. } => {
                for extension in extensions.iter_mut() {
                    let bare = extension.trim().trim_start_matches(['*', '.']).trim_start();
                    if bare.len() != extension.len() {
                        *extension = bare.into();
                    }
                }
                extensions.retain(|extension| !extension.is_empty());
            }
            _ => {}
        }
    }
}

/// DEFLATE level for `pack`. Kept low on purpose: each tab gets a layout up to ~20×/sec during a
/// scan, so compression must stay cheap. Level 1's fast/greedy matching skips the expensive
/// LZ77 search that dominates higher levels (it was ~37% of server CPU at level 6 on a large scan),
/// while still shrinking the repetitive rect stream well. `unpack` inflates identically regardless
/// of the level the sender used.
const COMPRESSION_LEVEL: u8 = 1;
/// Sanity backstop against a malicious/corrupt frame inflating to an unreasonable size.
const MAX_DECOMPRESSED: usize = 256 * 1024 * 1024;
/// The most a client's message may unpack to. Real ones are a few KB at most (a long filter or
/// path); the server's limit would let a ~250 KB frame make it fill 256 MiB for every message.
const MAX_CLIENT_DECOMPRESSED: usize = 1024 * 1024;
/// The most a client's message may take on the wire: what `ClientMessage::decode` takes at most,
/// `MAX_CLIENT_DECOMPRESSED` and the flag byte. `pack` deflates a message only when that makes it
/// smaller, so none it makes is longer. The server refuses a bigger WebSocket message or frame
/// before reading it all, rather than buffer tens of MB only to have `decode` refuse them.
pub const MAX_CLIENT_MESSAGE: usize = MAX_CLIENT_DECOMPRESSED + 1;
/// The shortest payload `pack` tries to deflate. Below it deflate can't save anything worth having,
/// and most of what's sent that small (a phase change, a viewport, a depth) can't be shrunk at all;
/// trying would still set up a compressor, which allocates hundreds of KB, for every message.
const MIN_DEFLATE: usize = 64;
/// The flag byte at the end of a message: its payload went as it was.
const RAW: u8 = 0;
/// The flag byte at the end of a message: its payload was deflated.
const DEFLATED: u8 = 1;

/// `value` as it goes over the wire: postcard, packed.
fn encode(value: &(impl Serialize + ?Sized)) -> Vec<u8> {
    pack(postcard::to_allocvec(value).expect("wire types always serialize"))
}

/// A value `encode` made, or `None` if `data` isn't one or would unpack to more than `max` bytes.
/// A raw payload is read where it lies, with no copy.
fn decode<T: DeserializeOwned>(data: &[u8], max: usize) -> Option<T> {
    let (&flag, payload) = data.split_last()?;
    match flag {
        RAW if payload.len() <= max => postcard::from_bytes(payload).ok(),
        DEFLATED => {
            let inflated = miniz_oxide::inflate::decompress_to_vec_with_limit(payload, max).ok()?;
            postcard::from_bytes(&inflated).ok()
        }
        _ => None,
    }
}

/// `payload` with a flag byte after it: `DEFLATED` if it went deflated, `RAW` if not. Deflated only
/// when that shrinks it, so a message never grows by more than the flag. The flag goes last so it
/// is pushed onto whichever buffer is sent, the deflated one or `payload` itself, and neither is
/// copied.
fn pack(mut payload: Vec<u8>) -> Vec<u8> {
    if payload.len() >= MIN_DEFLATE {
        let mut deflated = miniz_oxide::deflate::compress_to_vec(&payload, COMPRESSION_LEVEL);
        if deflated.len() < payload.len() {
            deflated.push(DEFLATED);
            return deflated;
        }
    }
    payload.push(RAW);
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_roundtrip(msg: ClientMessage) -> ClientMessage {
        ClientMessage::decode(&msg.encode()).expect("client message should round-trip")
    }

    fn server_roundtrip(msg: ServerMessage) -> ServerMessage {
        ServerMessage::decode(&msg.encode()).expect("server message should round-trip")
    }

    fn sample_rects(count: usize) -> Vec<LayoutRect> {
        let kinds = [RectKind::Container, RectKind::Dir, RectKind::File, RectKind::OtherFiles];
        (0..count)
            .map(|i| LayoutRect {
                id: i as u64,
                parent_id: 0,
                x: i as f32 * 1.5,
                y: 2.0,
                w: 100.0,
                h: 50.0,
                name: format!("dir-{i}"),
                hue: (i % 360) as u16,
                size: 1000 + i as u64,
                depth: (i % 8) as u8,
                kind: kinds[i % kinds.len()],
                mtime: 1_700_000_000,
            })
            .collect()
    }

    #[test]
    fn header_height_zero_for_small_rect() {
        assert_eq!(header_height(60.0, 100.0), 0.0);
        assert_eq!(header_height(100.0, 30.0), 0.0);
        assert_eq!(header_height(50.0, 20.0), 0.0);
    }

    #[test]
    fn header_height_capped_at_18() {
        assert_eq!(header_height(200.0, 200.0), 18.0);
    }

    #[test]
    fn header_height_proportional_in_mid_range() {
        assert_eq!(header_height(200.0, 100.0), 15.0);
    }

    #[test]
    fn header_height_zero_when_below_min() {
        assert_eq!(header_height(200.0, 40.0), 0.0);
    }

    #[test]
    fn only_containers_have_a_header() {
        let rect = |kind| LayoutRect {
            w: 200.0,
            h: 200.0,
            kind,
            ..LayoutRect::default()
        };
        assert_eq!(rect(RectKind::Container).header_height(), 18.0);
        for kind in [RectKind::Dir, RectKind::File, RectKind::OtherFiles] {
            assert_eq!(rect(kind).header_height(), 0.0);
        }
    }

    #[test]
    fn viewport_round_trips() {
        assert_eq!(
            client_roundtrip(ClientMessage::Viewport {
                width: 800.0,
                height: 600.0,
            }),
            ClientMessage::Viewport {
                width: 800.0,
                height: 600.0,
            }
        );
    }

    #[test]
    fn viewport_is_clamped_to_a_drawable_size() {
        let viewport = |width, height| match client_roundtrip(ClientMessage::Viewport { width, height }) {
            ClientMessage::Viewport { width, height } => (width, height),
            other => panic!("{other:?}"),
        };
        assert_eq!(viewport(f32::NAN, 600.0), (0.0, 600.0));
        assert_eq!(viewport(f32::INFINITY, -5.0), (0.0, 0.0));
        assert_eq!(viewport(1e9, 720.0), (MAX_VIEWPORT, 720.0));
        assert_eq!(viewport(1280.0, 720.0), (1280.0, 720.0));
    }

    #[test]
    fn navigate_round_trips() {
        assert_eq!(
            client_roundtrip(ClientMessage::Navigate { id: 42 }),
            ClientMessage::Navigate { id: 42 }
        );
    }

    #[test]
    fn reveal_file_round_trips() {
        let msg = ClientMessage::RevealFile {
            dir_id: 5,
            name: "hello.txt".into(),
        };
        assert_eq!(client_roundtrip(msg.clone()), msg);
    }

    #[test]
    fn scan_path_unicode_round_trips() {
        let msg = ClientMessage::ScanPath {
            path: "/tmp/日本語".into(),
        };
        assert_eq!(client_roundtrip(msg.clone()), msg);
    }

    #[test]
    fn rescan_round_trips() {
        assert_eq!(client_roundtrip(ClientMessage::Rescan), ClientMessage::Rescan);
    }

    #[test]
    fn drawn_round_trips() {
        assert_eq!(
            client_roundtrip(ClientMessage::Drawn { ms: 85 }),
            ClientMessage::Drawn { ms: 85 }
        );
    }

    #[test]
    fn set_depth_is_clamped() {
        assert_eq!(
            client_roundtrip(ClientMessage::SetDepth { depth: 5 }),
            ClientMessage::SetDepth { depth: 5 }
        );
        assert_eq!(
            client_roundtrip(ClientMessage::SetDepth { depth: 0 }),
            ClientMessage::SetDepth { depth: 1 }
        );
        assert_eq!(
            client_roundtrip(ClientMessage::SetDepth { depth: 255 }),
            ClientMessage::SetDepth { depth: 10 }
        );
    }

    #[test]
    fn color_modes_round_trip_and_unknown_ones_are_refused() {
        for mode in [ColorMode::Type, ColorMode::Age] {
            let msg = ClientMessage::ColorMode { mode };
            assert_eq!(client_roundtrip(msg.clone()), msg);
        }
        let mut unknown = postcard::to_allocvec(&ClientMessage::ColorMode { mode: ColorMode::Age }).unwrap();
        *unknown.last_mut().unwrap() = 7;
        assert_eq!(ClientMessage::decode(&pack(unknown)), None);
    }

    #[test]
    fn filter_round_trips() {
        let msg = ClientMessage::Filter {
            extensions: vec!["rs".into(), "toml".into(), "json".into()],
            min_size: 1024,
            name_pattern: "main".into(),
        };
        assert_eq!(client_roundtrip(msg.clone()), msg);
    }

    #[test]
    fn extensions_arrive_without_their_dot() {
        let filter = |extensions: Vec<Box<str>>| ClientMessage::Filter {
            extensions,
            min_size: 0,
            name_pattern: String::new(),
        };
        let msg = filter(vec![
            ".mp4".into(),
            "*.MOV".into(),
            "rs".into(),
            ".".into(),
            "tar.gz".into(),
        ]);
        let expected = filter(vec!["mp4".into(), "MOV".into(), "rs".into(), "tar.gz".into()]);
        assert_eq!(client_roundtrip(msg), expected);
        // Another client than the page may leave the spaces around them in.
        let spaced = filter(vec![" rs".into(), " .mp4 ".into(), "  ".into()]);
        assert_eq!(client_roundtrip(spaced), filter(vec!["rs".into(), "mp4".into()]));
    }

    /// A client's message is a few KB at most; one that would unpack to far more is refused rather
    /// than filling the server's memory.
    #[test]
    fn client_messages_unpack_to_a_small_limit() {
        let filter = |name_pattern: String| ClientMessage::Filter {
            extensions: Vec::new(),
            min_size: 0,
            name_pattern,
        };
        let long = filter("a".repeat(64 * 1024));
        assert_eq!(client_roundtrip(long.clone()), long);
        let huge = filter("a".repeat(2 * MAX_CLIENT_DECOMPRESSED));
        assert_eq!(ClientMessage::decode(&huge.encode()), None, "deflated");
        let mut raw = postcard::to_allocvec(&huge).unwrap();
        raw.push(RAW);
        assert_eq!(ClientMessage::decode(&raw), None, "raw");
        // A server's layout keeps its own, larger limit.
        let big_layout = ServerMessage::Layout(LayoutPayload {
            root_size: 0,
            dir_count: 0,
            scan_done: true,
            partial: false,
            scan_ms: 0,
            separator: '/',
            breadcrumb: Vec::new(),
            rects: sample_rects(40_000),
        });
        assert_eq!(server_roundtrip(big_layout.clone()), big_layout);
    }

    #[test]
    fn format_size_units() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024 * 1024), "1.00 MiB");
        assert_eq!(format_size(15 * 1024), "15.0 KiB");
        assert_eq!(format_size(500 * 1024), "500 KiB");
        assert_eq!(format_size(1 << 50), "1.00 PiB");
    }

    /// Three significant figures of the value as rounded, so rounding up crosses into the next
    /// decade or unit instead of printing a fourth figure.
    #[test]
    fn format_size_rounds_into_the_next_decade_or_unit() {
        assert_eq!(format_size(10_235), "10.0 KiB");
        assert_eq!(format_size(102_350), "100 KiB");
        assert_eq!(format_size(1_048_575), "1.00 MiB");
        assert_eq!(format_size(1_073_717_248), "1.00 GiB");
        assert_eq!(format_size(10_189), "9.95 KiB");
    }

    #[test]
    fn volume_lists_round_trip() {
        let volumes = vec![
            VolumeInfo::new("Macintosh HD".into(), "/".into(), 1_000, 400, "apfs".into()),
            VolumeInfo::new("データ".into(), "/Volumes/データ".into(), 10, 20, "exfat".into()),
        ];
        assert_eq!(
            VolumeInfo::decode_list(&VolumeInfo::encode_list(&volumes)),
            Some(volumes)
        );
        assert_eq!(VolumeInfo::decode_list(&[]), None);
    }

    #[test]
    fn phase_messages_round_trip() {
        for msg in [
            ServerMessage::ScanStart,
            ServerMessage::PickerMode,
            ServerMessage::AwaitingStart,
        ] {
            assert_eq!(server_roundtrip(msg.clone()), msg);
        }
    }

    #[test]
    fn small_layout_round_trips() {
        let msg = ServerMessage::Layout(LayoutPayload {
            root_size: 10_000,
            dir_count: 3,
            scan_done: true,
            partial: true,
            scan_ms: 4_200,
            separator: '\\',
            breadcrumb: vec![BreadcrumbEntry {
                id: 7,
                name: "root".into(),
            }],
            rects: sample_rects(1),
        });
        assert_eq!(server_roundtrip(msg.clone()), msg);
    }

    #[test]
    fn large_layout_round_trips_and_compresses() {
        let payload = LayoutPayload {
            root_size: 5_000_000,
            dir_count: 1000,
            scan_done: false,
            partial: false,
            scan_ms: 0,
            separator: '/',
            breadcrumb: vec![BreadcrumbEntry {
                id: 0,
                name: String::new(),
            }],
            rects: sample_rects(1000),
        };
        let msg = ServerMessage::Layout(payload);
        let encoded = msg.encode();
        // The repetitive rect stream should compress.
        assert_eq!(encoded.last(), Some(&DEFLATED), "large layout should be deflated");
        assert!(encoded.len() < postcard::to_allocvec(&msg).unwrap().len());
        assert_eq!(server_roundtrip(msg.clone()), msg);
    }

    /// A message too short for deflate to help goes as it is, with only the flag byte added, and so
    /// does one deflate can't shrink.
    #[test]
    fn short_messages_go_raw() {
        for msg in [ServerMessage::ScanStart, ServerMessage::PickerMode] {
            let encoded = msg.encode();
            assert_eq!(encoded.last(), Some(&RAW), "{msg:?}");
            assert_eq!(encoded[..encoded.len() - 1], postcard::to_allocvec(&msg).unwrap());
        }
        // Not even tried below `MIN_DEFLATE`, however well it would deflate.
        assert_eq!(pack(vec![0; MIN_DEFLATE - 1]).last(), Some(&RAW));
        assert_eq!(pack(vec![0; MIN_DEFLATE]).last(), Some(&DEFLATED));
        // Long enough to try, but random bytes don't deflate.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let noise: Vec<u8> = (0..4096)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let packed = pack(noise.clone());
        assert_eq!(packed.last(), Some(&RAW));
        assert_eq!(packed[..noise.len()], noise[..]);
    }

    /// The server's WebSocket limit (`MAX_CLIENT_MESSAGE`) never refuses a message the codec would
    /// take: the largest takes exactly that, sent raw as another client than the page might.
    #[test]
    fn the_largest_client_message_fits_the_wire_limit() {
        let filter = |length| ClientMessage::Filter {
            extensions: Vec::new(),
            min_size: 0,
            name_pattern: "a".repeat(length),
        };
        let raw = |message: &ClientMessage| {
            let mut raw = postcard::to_allocvec(message).unwrap();
            raw.push(RAW);
            raw
        };
        let overhead = postcard::to_allocvec(&filter(0x10000)).unwrap().len() - 0x10000;
        let largest = filter(MAX_CLIENT_DECOMPRESSED - overhead);
        assert_eq!(raw(&largest).len(), MAX_CLIENT_MESSAGE);
        assert_eq!(ClientMessage::decode(&raw(&largest)), Some(largest));
        let over = filter(MAX_CLIENT_DECOMPRESSED - overhead + 1);
        assert_eq!(ClientMessage::decode(&raw(&over)), None, "a byte over");
    }

    #[test]
    fn decode_empty_or_garbage_returns_none() {
        assert!(ClientMessage::decode(&[]).is_none());
        assert!(ServerMessage::decode(&[]).is_none());
        // Flag byte present but body is not a valid message.
        assert!(ClientMessage::decode(&[0xff, 0xff, 0xff, RAW]).is_none());
        // A deflated body that isn't deflate.
        assert!(ClientMessage::decode(&[0xff, 0xff, 0xff, DEFLATED]).is_none());
        // Unknown compression flag.
        assert!(ClientMessage::decode(&[0, 0, 2]).is_none());
    }
}
