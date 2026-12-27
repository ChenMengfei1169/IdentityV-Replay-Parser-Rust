//! Bundled map artwork.
//!
//! Every map ships two renderings compiled into the binary:
//!
//! * [`MapStyle::Detail`] (default) - the in-game **map detail** (平面图) with
//!   its per-floor views (`户外`, `1F`, `2F`, ...). Each floor image is the
//!   matching subset of the `p_detail` nodes in `battle_map_detail_N.csb`:
//!   - 户外 draws every base layer (`p_layer_1..5`, the outdoor `p_layer_6`
//!     building roofs, grid lines);
//!   - 1F / 2F swaps each `p_layer_6/img_k` for its `img_k_inside` /
//!     `img_k_inside_2` node (interior walls and obstacles), together with the
//!     matching `p_inside/p_layer_6_img_k_inside(_2)` container (extra
//!     interior layers), while buildings without that floor keep their base
//!     appearance.
//!   Floor sets follow the wiki's map style tabs; 永眠镇 only has `户外`/`2F`
//!   (its single interior set is shown as 2F) and 白沙街疯人院 has a single
//!   `全图`. Every mask node (`img_map_mask_*` / `img_mask.png`) is excluded:
//!   those soft translucent UI masks would show up as abrupt light patches.
//!   Floor images live at `assets/maps/<stem>/<floor-key>.png`.
//! * [`MapStyle::Radar`] (alternate / fallback) - the game's realistic radar
//!   minimap texture (`image/map_top_view/img_monitor_map_*.png`, or the large
//!   variant for maps the radar itself borrows from it), stored at
//!   `assets/maps/radar/<stem>.png`. It is the automatic fallback when a map
//!   has no map-detail layout (闪金石窟 ships none) and can be selected
//!   explicitly in the analysis window.
//!
//! Each view owns its world rectangle `(min_x, max_x, min_z, max_z)` such that
//! [`crate::gui::projection::Projection`]'s default orientation (`+x` right,
//! `+z` up) draws every world point where the game draws it:
//!
//! * Radar views: `map_center` at the picture center, `map_scale` px/m, padded
//!   to the PNG size (`pydata.scene_map_info`, radar scene config).
//! * Detail views: the panel space is calibrated against the map's known world
//!   geometry (obstacle layers against replay tracks, gates and the radar
//!   frame). All floors of one map share the same panel canvas, so they share
//!   one world rectangle. Panel art is authored in its own pixel aspect, so a
//!   detail rectangle need not match its PNG aspect ratio; the projection
//!   stretches the world rectangle onto the picture, reproducing the panel
//!   pixels.

use std::sync::Arc;

use eframe::egui;
use rayon::prelude::*;

/// How one map is rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MapStyle {
    /// In-game map detail (平面图) with floor views.
    Detail,
    /// Realistic radar minimap texture, kept as an alternate view / fallback.
    Radar,
}

impl MapStyle {
    pub const ALL: [MapStyle; 2] = [MapStyle::Detail, MapStyle::Radar];

    pub fn label(self) -> &'static str {
        match self {
            MapStyle::Detail => "平面图（地图详情）",
            MapStyle::Radar => "写实雷达图（备选）",
        }
    }
}

/// One drawing of a map plus the world rectangle it covers.
#[derive(Clone, Copy)]
pub struct MapView {
    /// Fixed world-space footprint, `(min_x, max_x, min_z, max_z)`.
    ///
    /// Projecting this rectangle onto the PNG's full pixel size reproduces the
    /// game's own placement of world coordinates on the picture (`+x` right,
    /// `+z` up).
    pub world: (f64, f64, f64, f64),
    /// PNG bytes compiled into the binary.
    pub bytes: &'static [u8],
}

/// One selectable floor of the map-detail panel.
pub struct MapFloor {
    /// Stable file stem (also the PNG name under `assets/maps/<stem>/`).
    pub key: &'static str,
    /// Text shown in the analysis window (`户外`, `1F`, `2F`, `全图`).
    pub label: &'static str,
    /// PNG bytes compiled into the binary.
    pub bytes: &'static [u8],
}

/// The map-detail panel: one shared panel canvas rendered once per floor.
pub struct DetailArt {
    /// World rectangle covered by the panel canvas (all floors share it).
    pub world: (f64, f64, f64, f64),
    /// Floor views, outdoor first.
    pub floors: &'static [MapFloor],
}

/// One bundled map.
pub struct MapAsset {
    /// Name exactly as the replay records it.
    pub name: &'static str,
    /// Path-safe English stem, also the folder name under `assets/maps`.
    pub stem: &'static str,
    /// Default 平面图 views; `None` when the client ships no map-detail layout.
    pub detail: Option<DetailArt>,
    /// Realistic radar minimap texture, used as the alternate view and as the
    /// automatic fallback when `detail` is absent.
    pub radar: MapView,
}

/// Every map the pack ships artwork for.
pub const MAPS: &[MapAsset] = &[
    MapAsset {
        name: "军工厂",
        stem: "military_factory",
        detail: Some(DetailArt {
            world: (653.9, 2343.1, 509.0, 2534.7),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/military_factory/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/military_factory/1f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (697.4, 2386.6, 480.0, 2480.0),
            bytes: include_bytes!("../../assets/maps/radar/military_factory.png"),
        },
    },
    MapAsset {
        name: "圣心医院",
        stem: "sacred_heart_hospital",
        detail: Some(DetailArt {
            // Calibrated against the game radar texture: the panel canvas is
            // the radar frame scaled ~2.657x with the same aspect (uniform
            // px/m on both axes).
            world: (-808.5, 800.4, -949.5, 735.9),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/sacred_heart_hospital/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/sacred_heart_hospital/1f.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/sacred_heart_hospital/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-866.0, 804.0, -908.6, 894.6),
            bytes: include_bytes!("../../assets/maps/radar/sacred_heart_hospital.png"),
        },
    },
    MapAsset {
        name: "红教堂",
        stem: "red_church",
        detail: Some(DetailArt {
            world: (-756.9, 880.7, -896.6, 894.1),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/red_church/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/red_church/1f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-912.9, 912.9, -912.9, 912.9),
            bytes: include_bytes!("../../assets/maps/radar/red_church.png"),
        },
    },
    MapAsset {
        name: "永眠镇",
        stem: "eternal_sleep_town",
        detail: Some(DetailArt {
            world: (-111.1, 1684.5, -1182.8, 644.1),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/eternal_sleep_town/outdoor.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/eternal_sleep_town/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-108.5, 1484.5, -1200.4, 656.4),
            bytes: include_bytes!("../../assets/maps/radar/eternal_sleep_town.png"),
        },
    },
    MapAsset {
        name: "唐人街",
        stem: "chinatown",
        detail: Some(DetailArt {
            world: (-829.5, 872.3, -753.7, 723.8),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/chinatown/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/chinatown/1f.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/chinatown/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-857.1, 849.1, -735.4, 720.6),
            bytes: include_bytes!("../../assets/maps/radar/chinatown.png"),
        },
    },
    MapAsset {
        name: "不归林",
        stem: "forest_of_no_return",
        detail: Some(DetailArt {
            world: (-764.4, 817.8, -715.6, 740.2),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/forest_of_no_return/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/forest_of_no_return/1f.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/forest_of_no_return/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-753.2, 753.2, -762.5, 762.5),
            bytes: include_bytes!("../../assets/maps/radar/forest_of_no_return.png"),
        },
    },
    MapAsset {
        name: "湖景村",
        stem: "lakeside_village",
        detail: Some(DetailArt {
            world: (-1121.5, 1074.2, -1087.8, 991.4),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/lakeside_village/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/lakeside_village/1f.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/lakeside_village/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-1182.2, 1216.2, -1130.4, 1116.4),
            bytes: include_bytes!("../../assets/maps/radar/lakeside_village.png"),
        },
    },
    MapAsset {
        name: "月亮河公园",
        stem: "moonlit_river_park",
        detail: Some(DetailArt {
            world: (-1082.7, 1085.9, -647.6, 660.9),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/moonlit_river_park/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/moonlit_river_park/1f.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/moonlit_river_park/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-1090.6, 1090.6, -753.2, 753.2),
            bytes: include_bytes!("../../assets/maps/radar/moonlit_river_park.png"),
        },
    },
    MapAsset {
        name: "里奥的回忆",
        stem: "leo_memory",
        detail: Some(DetailArt {
            world: (693.0, 2380.1, 407.1, 2536.7),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/leo_memory/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/leo_memory/1f.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/leo_memory/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (697.4, 2386.6, 480.0, 2480.0),
            bytes: include_bytes!("../../assets/maps/radar/leo_memory.png"),
        },
    },
    MapAsset {
        name: "白沙街疯人院",
        stem: "white_sand_street_asylum",
        detail: Some(DetailArt {
            world: (-1046.6, 1730.2, -517.0, 959.4),
            floors: &[MapFloor {
                key: "all",
                label: "全图",
                bytes: include_bytes!("../../assets/maps/white_sand_street_asylum/all.png"),
            }],
        }),
        radar: MapView {
            world: (-1163.0, 1763.0, -652.6, 804.6),
            bytes: include_bytes!("../../assets/maps/radar/white_sand_street_asylum.png"),
        },
    },
    MapAsset {
        name: "闪金石窟",
        stem: "glowing_gold_cavern",
        // No battle_map_detail_* layout covers this map, so only the realistic
        // radar texture exists; it serves as both default and alternate view.
        detail: None,
        radar: MapView {
            world: (-1123.8, 857.8, -852.1, 488.1),
            bytes: include_bytes!("../../assets/maps/radar/glowing_gold_cavern.png"),
        },
    },
    MapAsset {
        name: "克雷伯格赛马场",
        stem: "kreiburg_racecourse",
        detail: Some(DetailArt {
            world: (-1321.3, 906.4, -1011.4, 896.0),
            floors: &[
                MapFloor {
                    key: "outdoor",
                    label: "户外",
                    bytes: include_bytes!("../../assets/maps/kreiburg_racecourse/outdoor.png"),
                },
                MapFloor {
                    key: "1f",
                    label: "1F",
                    bytes: include_bytes!("../../assets/maps/kreiburg_racecourse/1f.png"),
                },
                MapFloor {
                    key: "2f",
                    label: "2F",
                    bytes: include_bytes!("../../assets/maps/kreiburg_racecourse/2f.png"),
                },
            ],
        }),
        radar: MapView {
            world: (-1326.2, 931.2, -1013.2, 893.2),
            bytes: include_bytes!("../../assets/maps/radar/kreiburg_racecourse.png"),
        },
    },
];

/// Alternative replay spellings that share one map drawing.
///
/// The night version of 红教堂 has its own map id in the replay metadata but
/// the game draws it from the same layouts and textures.
const ALIASES: &[(&str, &str)] = &[("红教堂(夜)", "红教堂")];

/// Looks up one map by the name stored in the replay.
pub fn find(map_name: &str) -> Option<&'static MapAsset> {
    let trimmed = map_name.trim();
    let canonical = ALIASES
        .iter()
        .find(|(alias, _)| *alias == trimmed)
        .map_or(trimmed, |(_, target)| *target);
    MAPS.iter().find(|asset| asset.name == canonical)
}

/// All detail floor views of one map (`户外` first); empty when the map has
/// no detail artwork.
pub fn floors(map_name: &str) -> &'static [MapFloor] {
    find(map_name)
        .and_then(|asset| asset.detail.as_ref())
        .map_or(&[], |detail| detail.floors)
}

/// Number of selectable detail floors of one map.
pub fn floor_count(map_name: &str) -> usize {
    floors(map_name).len()
}

/// One resolved picture source after applying the radar fallback.
struct Picked {
    style: MapStyle,
    floor: Option<usize>,
    floor_label: Option<&'static str>,
    world: (f64, f64, f64, f64),
    bytes: &'static [u8],
}

/// Resolves `style`/`floor`, falling back to the radar texture when the map
/// has no detail artwork (or no floor view at all).
fn pick(asset: &'static MapAsset, style: MapStyle, floor: usize) -> Picked {
    if style == MapStyle::Detail {
        if let Some(detail) = &asset.detail {
            if !detail.floors.is_empty() {
                let index = floor.min(detail.floors.len() - 1);
                let view = &detail.floors[index];
                return Picked {
                    style: MapStyle::Detail,
                    floor: Some(index),
                    floor_label: Some(view.label),
                    world: detail.world,
                    bytes: view.bytes,
                };
            }
        }
    }
    Picked {
        style: MapStyle::Radar,
        floor: None,
        floor_label: None,
        world: asset.radar.world,
        bytes: asset.radar.bytes,
    }
}

/// World frame of one map in the requested style and floor, or `None` when
/// the map is not bundled. Floor indices past the end clamp to the last floor;
/// maps without detail artwork fall back to the radar frame.
pub fn world_frame_selected(
    map_name: &str,
    style: MapStyle,
    floor: usize,
) -> Option<(f64, f64, f64, f64)> {
    find(map_name).map(|asset| pick(asset, style, floor).world)
}

/// World frame of one map in the requested style (outdoor floor).
pub fn world_frame_with(map_name: &str, style: MapStyle) -> Option<(f64, f64, f64, f64)> {
    world_frame_selected(map_name, style, 0)
}

/// Default world frame (outdoor detail view, radar when no detail exists).
pub fn world_frame(map_name: &str) -> Option<(f64, f64, f64, f64)> {
    world_frame_selected(map_name, MapStyle::Detail, 0)
}

/// A decoded map picture ready for upload to an egui texture.
#[derive(Debug)]
pub struct MapPicture {
    pub name: &'static str,
    /// The style actually decoded (differs from the request on maps without a
    /// detail view).
    pub style: MapStyle,
    /// Detail floor index actually decoded (`None` for the radar texture).
    pub floor: Option<usize>,
    /// Label of the decoded floor (`户外` / `1F` / `2F` / `全图`).
    pub floor_label: Option<&'static str>,
    pub size: [usize; 2],
    /// World rectangle this picture covers; see [`MapView::world`].
    pub world: (f64, f64, f64, f64),
    /// Straight-alpha RGBA8 pixels, tightly packed.
    pub rgba: Vec<u8>,
    /// True when every pixel is known to be fully opaque (the source PNG had
    /// no alpha channel), letting texture conversion skip premultiplication.
    pub opaque: bool,
}

/// Summary shown under the map picture in the analysis window.
#[derive(Clone, Copy, Debug)]
pub struct MapStatus {
    pub size: [usize; 2],
    /// Style actually drawn (differs from the request when a map has no
    /// detail view and falls back to the radar texture).
    pub style: MapStyle,
    /// Label of the detail floor actually drawn (`户外` / `1F` / `2F` / `全图`);
    /// `None` for the radar texture.
    pub floor_label: Option<&'static str>,
    /// World rectangle the picture covers.
    pub world: (f64, f64, f64, f64),
}

/// A decoded map picture already uploaded as an egui texture.
#[derive(Clone)]
pub struct MapCache {
    /// Map name, requested style and floor the cache belongs to.
    pub key: (String, MapStyle, usize),
    pub texture: Option<egui::TextureHandle>,
    pub status: Result<MapStatus, String>,
    /// Decoded pixels kept alongside the texture so exporting the analysis
    /// picture reuses them instead of PNG-decoding the map a second time.
    pub picture: Option<Arc<MapPicture>>,
}

/// Decoded picture plus its CPU-side texture image, ready for upload.
pub struct PreparedMap {
    pub image: egui::ColorImage,
    pub status: MapStatus,
    pub picture: Arc<MapPicture>,
}

/// Converts a decoded picture into an uploadable CPU image off the decoder's
/// critical path; safe to call from rayon parallel iterators.
pub fn prepare_picture(picture: MapPicture) -> PreparedMap {
    let image = color_image_from_picture(&picture);
    let status = map_status(&picture);
    PreparedMap {
        image,
        status,
        picture: Arc::new(picture),
    }
}

fn map_status(picture: &MapPicture) -> MapStatus {
    MapStatus {
        size: picture.size,
        style: picture.style,
        floor_label: picture.floor_label,
        world: picture.world,
    }
}

/// Builds the premultiplied egui pixel grid from straight RGBA bytes.
/// Opaque pictures avoid the per-pixel premultiply pass and run in parallel.
fn color_image_from_picture(picture: &MapPicture) -> egui::ColorImage {
    use eframe::egui::Color32;
    let pixels: Vec<Color32> = if picture.opaque {
        picture
            .rgba
            .par_chunks_exact(4)
            .map(|pixel| Color32::from_rgb(pixel[0], pixel[1], pixel[2]))
            .collect()
    } else {
        picture
            .rgba
            .par_chunks_exact(4)
            .map(|pixel| Color32::from_rgba_unmultiplied(pixel[0], pixel[1], pixel[2], pixel[3]))
            .collect()
    };
    egui::ColorImage::new(picture.size, pixels)
}

/// Uploads one prepared map to the texture manager and wraps it in a cache
/// entry. Splitting preparation (parallel, CPU-only) from upload lets the
/// prefetch job convert every floor concurrently and upload them in order.
pub fn upload_prepared(
    context: &egui::Context,
    key: (String, MapStyle, usize),
    prepared: Result<PreparedMap, String>,
) -> MapCache {
    match prepared {
        Ok(prepared) => {
            let texture = context.load_texture(
                format!(
                    "idv_map_overview:{}:{:?}:{:?}",
                    key.0, prepared.picture.style, prepared.picture.floor
                ),
                prepared.image,
                egui::TextureOptions::LINEAR,
            );
            MapCache {
                key,
                texture: Some(texture),
                status: Ok(prepared.status),
                picture: Some(prepared.picture),
            }
        }
        Err(error) => MapCache {
            key,
            texture: None,
            status: Err(error),
            picture: None,
        },
    }
}

/// Turns a decoded picture (or its error) into an uploadable cache entry.
///
/// `egui::Context` and its texture manager are synchronized, so this may be
/// called from a background worker thread; the texture is picked up on the
/// next repaint.
pub fn load_map_cache(
    context: &egui::Context,
    key: (String, MapStyle, usize),
    loaded: Result<MapPicture, String>,
) -> MapCache {
    upload_prepared(context, key, loaded.map(prepare_picture))
}

/// Every cache key the analysis window can request for one map: all detail
/// floors plus the radar texture. Unknown maps have no keys.
pub fn cache_keys(map_name: &str) -> Vec<(MapStyle, usize)> {
    if find(map_name).is_none() {
        return Vec::new();
    }
    let detail = floors(map_name).len();
    let mut keys = Vec::with_capacity(detail.max(1) + 1);
    if detail == 0 {
        // Maps without detail art fall back to the radar picture for the
        // Detail style request as well.
        keys.push((MapStyle::Detail, 0));
    } else {
        for floor in 0..detail {
            keys.push((MapStyle::Detail, floor));
        }
    }
    keys.push((MapStyle::Radar, 0));
    keys
}

/// Pixel budget for one map picture.
///
/// The detail panels are at most ~1976x872 px and the radar textures ~1020 px
/// on the long side, so this allows plenty of headroom (~5 M pixels) per
/// picture.
const MAX_PIXELS: usize = 5_000_000;

/// Decodes the default (outdoor detail, or radar fallback) picture of one map.
pub fn picture(map_name: &str) -> Result<MapPicture, String> {
    picture_selected(map_name, MapStyle::Detail, 0)
}

/// Decodes the requested style of one map at its first floor.
pub fn picture_with(map_name: &str, style: MapStyle) -> Result<MapPicture, String> {
    picture_selected(map_name, style, 0)
}

/// Decodes the requested style and floor of one map. `floor` is clamped to the
/// map's floor list; maps without detail artwork fall back to the radar view.
pub fn picture_selected(
    map_name: &str,
    style: MapStyle,
    floor: usize,
) -> Result<MapPicture, String> {
    let asset = find(map_name).ok_or_else(|| format!("内置地图资源中没有「{map_name}」"))?;
    let picked = pick(asset, style, floor);
    decode_png(
        asset.name,
        picked.style,
        picked.floor,
        picked.floor_label,
        picked.world,
        picked.bytes,
    )
}

/// Decodes PNG bytes into tightly packed RGBA8.
fn decode_png(
    name: &'static str,
    style: MapStyle,
    floor: Option<usize>,
    floor_label: Option<&'static str>,
    world: (f64, f64, f64, f64),
    bytes: &'static [u8],
) -> Result<MapPicture, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    // Keep the PNG crate from appending an alpha channel itself: its RGB ->
    // RGBA expansion is a serial pass (~7 ms on a detail panel), while our
    // parallel expansion below adds the same alpha bytes in ~1-2 ms.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|error| format!("内置地图「{name}」信息损坏：{error}"))?;
    let (width, height) = reader.info().size();
    if width as usize * height as usize > MAX_PIXELS {
        return Err(format!("内置地图「{name}」尺寸异常：{width}×{height}"));
    }
    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| format!("内置地图「{name}」尺寸异常"))?;
    let mut buffer = vec![0; buffer_size];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|error| format!("内置地图「{name}」解码失败：{error}"))?;
    let (pixels, opaque) = match info.color_type {
        png::ColorType::Rgba => (buffer, false),
        png::ColorType::Rgb => (rgba_from_channels(&buffer, 3), true),
        png::ColorType::Grayscale => (rgba_from_channels(&buffer, 1), true),
        png::ColorType::GrayscaleAlpha => (rgba_from_channels(&buffer, 2), false),
        png::ColorType::Indexed => return Err(format!("内置地图「{name}」是索引色")),
    };
    Ok(MapPicture {
        name,
        style,
        floor,
        floor_label,
        size: [info.width as usize, info.height as usize],
        world,
        rgba: pixels,
        opaque,
    })
}

/// Pixels below which thread fan-out costs more than a serial expand.
const PARALLEL_EXPAND_PIXELS: usize = 65_536;

/// Writes one pixel from a 1/2/3 channel source as RGBA8.
#[inline(always)]
fn expand_pixel(dst: &mut [u8], src: &[u8], channels: usize) {
    let (r, g, b, a) = match channels {
        1 => (src[0], src[0], src[0], 255),
        2 => (src[0], src[0], src[0], src[1]),
        _ => (src[0], src[1], src[2], 255),
    };
    dst[0] = r;
    dst[1] = g;
    dst[2] = b;
    dst[3] = a;
}

/// Expands a 1/2/3/4 channel buffer to RGBA8, in parallel for big pictures.
fn rgba_from_channels(buffer: &[u8], channels: usize) -> Vec<u8> {
    if channels == 4 {
        return buffer.to_vec();
    }
    let count = buffer.len() / channels;
    let mut out = vec![0u8; count * 4];
    let parallel = count >= PARALLEL_EXPAND_PIXELS && rayon::current_num_threads() > 1;
    if parallel {
        out.par_chunks_exact_mut(4)
            .zip(buffer.par_chunks_exact(channels))
            .for_each(|(dst, src)| expand_pixel(dst, src, channels));
    } else {
        for (dst, src) in out.chunks_exact_mut(4).zip(buffer.chunks_exact(channels)) {
            expand_pixel(dst, src, channels);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_channels_are_rgba() {
        assert_eq!(rgba_from_channels(&[1, 2, 3], 3), vec![1, 2, 3, 255]);
        assert_eq!(rgba_from_channels(&[7], 1), vec![7, 7, 7, 255]);
        assert_eq!(rgba_from_channels(&[7, 9], 2), vec![7, 7, 7, 9]);
        assert_eq!(rgba_from_channels(&[1, 2, 3, 4], 4), vec![1, 2, 3, 4]);
    }

    #[test]
    fn every_bundled_map_name_is_unique_and_decodes() {
        let mut seen = std::collections::HashSet::new();
        for asset in MAPS {
            assert!(seen.insert(asset.name), "duplicate map name {}", asset.name);
            assert!(
                !asset.radar.bytes.is_empty(),
                "{} has no radar bytes",
                asset.stem
            );

            let mut floor_labels = Vec::new();
            if let Some(detail) = &asset.detail {
                assert!(
                    !detail.floors.is_empty(),
                    "{} detail has no floors",
                    asset.stem
                );
                for (index, floor) in detail.floors.iter().enumerate() {
                    floor_labels.push(floor.label);
                    assert!(
                        !floor.bytes.is_empty(),
                        "{} {} has no bytes",
                        asset.stem,
                        floor.key
                    );
                    let picture = picture_selected(asset.name, MapStyle::Detail, index)
                        .expect("bundled detail floor decodes");
                    assert_eq!(picture.style, MapStyle::Detail);
                    assert_eq!(picture.floor, Some(index));
                    assert_eq!(picture.floor_label, Some(floor.label));
                    assert_eq!(picture.world, detail.world);
                    assert!(picture.size[0] > 0 && picture.size[1] > 0);
                    assert_eq!(
                        picture.rgba.len(),
                        picture.size[0] * picture.size[1] * 4,
                        "{} {} is not tightly packed RGBA",
                        asset.stem,
                        floor.key
                    );
                }
                // Indices past the last floor clamp to the last one.
                let clamped =
                    picture_selected(asset.name, MapStyle::Detail, detail.floors.len() + 7)
                        .expect("clamped floor decodes");
                assert_eq!(clamped.floor, Some(detail.floors.len() - 1));
            } else {
                // No detail artwork: the requested detail style falls back.
                let picture = picture_selected(asset.name, MapStyle::Detail, 1)
                    .expect("fallback radar decodes");
                assert_eq!(picture.style, MapStyle::Radar);
                assert_eq!(picture.floor, None);
                assert_eq!(picture.floor_label, None);
                assert_eq!(picture.world, asset.radar.world);
            }

            let radar = picture_selected(asset.name, MapStyle::Radar, 5).expect("radar decodes");
            assert_eq!(radar.style, MapStyle::Radar);
            assert_eq!(radar.floor, None);
            assert_eq!(radar.floor_label, None);
            assert_eq!(radar.world, asset.radar.world);
            assert!(radar.size[0] > 0 && radar.size[1] > 0);
            assert_eq!(
                radar.rgba.len(),
                radar.size[0] * radar.size[1] * 4,
                "{} radar is not tightly packed RGBA",
                asset.stem
            );
            // Radar textures are conformal: world aspect = PNG aspect.
            let (min_x, max_x, min_z, max_z) = asset.radar.world;
            let world_aspect = (max_x - min_x) / (max_z - min_z);
            let picture_aspect = radar.size[0] as f64 / radar.size[1] as f64;
            assert!(
                (world_aspect - picture_aspect).abs() < 0.01,
                "{} radar aspect {world_aspect:.4} != picture {picture_aspect:.4}",
                asset.stem
            );
        }
        assert_eq!(seen.len(), 12);
    }

    #[test]
    fn unknown_map_reports_a_readable_error() {
        let error = picture("不存在的地图").unwrap_err();
        assert!(error.contains("内置地图资源"), "{error}");
    }

    #[test]
    fn every_map_declares_an_ordered_world_frame() {
        for asset in MAPS {
            let mut worlds = vec![asset.radar.world];
            if let Some(detail) = &asset.detail {
                worlds.push(detail.world);
            }
            for world in worlds {
                let (min_x, max_x, min_z, max_z) = world;
                assert!(min_x < max_x, "{} x frame reversed", asset.stem);
                assert!(min_z < max_z, "{} z frame reversed", asset.stem);
                // A frame narrower than 200 m would make the projection useless.
                assert!(max_x - min_x > 200.0, "{} x frame too narrow", asset.stem);
                assert!(max_z - min_z > 200.0, "{} z frame too narrow", asset.stem);
            }
        }
    }

    #[test]
    fn detail_is_default_and_radar_is_the_alternate() {
        let asset = find("红教堂").expect("red church");
        let detail = asset.detail.as_ref().expect("red church has a detail view");
        assert_ne!(detail.world, asset.radar.world);
        let default_pic = picture("红教堂").expect("decodes");
        assert_eq!(default_pic.style, MapStyle::Detail);
        assert_eq!(default_pic.floor, Some(0));
        assert_eq!(default_pic.floor_label, Some("户外"));
        assert_eq!(default_pic.world, detail.world);
        let radar_pic = picture_with("红教堂", MapStyle::Radar).expect("decodes");
        assert_eq!(radar_pic.style, MapStyle::Radar);
        assert_eq!(radar_pic.world, asset.radar.world);
        assert_eq!(world_frame("红教堂"), Some(detail.world));
        assert_eq!(
            world_frame_with("红教堂", MapStyle::Radar),
            Some(asset.radar.world)
        );
    }

    #[test]
    fn floor_lists_follow_the_map_style_tabs() {
        let labels = |name: &str| -> Vec<&'static str> {
            floors(name).iter().map(|floor| floor.label).collect()
        };
        assert_eq!(labels("军工厂"), vec!["户外", "1F"]);
        assert_eq!(labels("红教堂"), vec!["户外", "1F"]);
        assert_eq!(labels("圣心医院"), vec!["户外", "1F", "2F"]);
        assert_eq!(labels("月亮河公园"), vec!["户外", "1F", "2F"]);
        assert_eq!(labels("湖景村"), vec!["户外", "1F", "2F"]);
        assert_eq!(labels("里奥的回忆"), vec!["户外", "1F", "2F"]);
        assert_eq!(labels("永眠镇"), vec!["户外", "2F"]);
        assert_eq!(labels("唐人街"), vec!["户外", "1F", "2F"]);
        assert_eq!(labels("不归林"), vec!["户外", "1F", "2F"]);
        assert_eq!(labels("白沙街疯人院"), vec!["全图"]);
        assert_eq!(labels("克雷伯格赛马场"), vec!["户外", "1F", "2F"]);
        assert!(floors("闪金石窟").is_empty());
        assert_eq!(floor_count("圣心医院"), 3);
        assert_eq!(floor_count("闪金石窟"), 0);
        assert_eq!(floors("红教堂(夜)").len(), floors("红教堂").len());
    }

    #[test]
    fn floors_share_the_panel_world_frame() {
        let asset = find("圣心医院").expect("hospital");
        let detail = asset.detail.as_ref().expect("detail");
        for index in 0..detail.floors.len() {
            let pic = picture_selected("圣心医院", MapStyle::Detail, index).expect("decodes");
            assert_eq!(pic.world, detail.world);
            assert_eq!(
                world_frame_selected("圣心医院", MapStyle::Detail, index),
                Some(detail.world)
            );
        }
        // A floor past the end clamps to the last one, same world frame.
        assert_eq!(
            world_frame_selected("圣心医院", MapStyle::Detail, 99),
            Some(detail.world)
        );
    }

    #[test]
    fn maps_without_detail_fall_back_to_the_radar_texture() {
        let asset = find("闪金石窟").expect("cavern");
        assert!(asset.detail.is_none());
        let default_pic = picture("闪金石窟").expect("decodes");
        assert_eq!(default_pic.style, MapStyle::Radar);
        assert_eq!(default_pic.world, asset.radar.world);
        assert_eq!(world_frame("闪金石窟"), Some(asset.radar.world));
    }

    #[test]
    fn world_frame_lookup_matches_the_asset() {
        assert_eq!(
            world_frame("唐人街"),
            find("唐人街").and_then(|a| a.detail.as_ref().map(|d| d.world))
        );
        assert!(world_frame("不存在的地图").is_none());
    }

    #[test]
    fn night_red_church_shares_the_day_drawing() {
        let day = find("红教堂").expect("red church");
        let night = find("红教堂(夜)").expect("night alias");
        assert!(std::ptr::eq(day, night));
        for floor in 0..floor_count("红教堂") {
            assert_eq!(
                picture_selected("红教堂(夜)", MapStyle::Detail, floor)
                    .expect("decodes")
                    .size,
                picture_selected("红教堂", MapStyle::Detail, floor)
                    .expect("decodes")
                    .size
            );
        }
        assert_eq!(
            picture_with("红教堂(夜)", MapStyle::Radar)
                .expect("decodes")
                .size,
            picture_with("红教堂", MapStyle::Radar)
                .expect("decodes")
                .size
        );
    }
}
