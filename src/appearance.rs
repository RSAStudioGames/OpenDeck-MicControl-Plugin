use base64::prelude::*;
use serde_json::Value;
use std::io::Cursor;

const ICONS: [[&[u8]; 2]; 2] = [
    [
        include_bytes!("../local.miccontrol.sdPlugin/icons/unmuted.png"),
        include_bytes!("../local.miccontrol.sdPlugin/icons/muted.png"),
    ],
    [
        include_bytes!("../local.miccontrol.sdPlugin/icons/filled-unmuted.png"),
        include_bytes!("../local.miccontrol.sdPlugin/icons/filled-muted.png"),
    ],
];

type Rgb = [u8; 3];
const BLACK: Rgb = [0; 3];
const WHITE: Rgb = [255; 3];

fn color(value: &Value, fallback: Rgb) -> Rgb {
    value
        .as_str()
        .and_then(|s| s.strip_prefix('#'))
        .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|s| u32::from_str_radix(s, 16).ok())
        .map(|n| [(n >> 16) as u8, (n >> 8) as u8, n as u8])
        .unwrap_or(fallback)
}

fn palette(settings: &Value, muted: bool) -> (Rgb, Rgb) {
    match settings["theme"].as_str() {
        Some("dark") => (WHITE, BLACK),
        Some("custom") => {
            let prefix = if muted { "muted" } else { "unmuted" };
            (
                color(&settings[format!("{prefix}Icon")], BLACK),
                color(&settings[format!("{prefix}Background")], WHITE),
            )
        }
        _ => (BLACK, WHITE),
    }
}

pub fn image(settings: &Value, muted: bool) -> Result<String, Box<dyn std::error::Error>> {
    let filled = settings["style"] == "filled";
    let source = ICONS[filled as usize][muted as usize];
    let mut decoder = png::Decoder::new(Cursor::new(source)).read_info()?;
    let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
    let info = decoder.next_frame(&mut pixels)?;
    let (fg, bg) = palette(settings, muted);
    // Use the original alpha channel as a mask so antialiased edges retain their shape.
    let mut rgb = Vec::with_capacity(pixels.len() / 4 * 3);
    for pixel in pixels.as_chunks::<4>().0 {
        let alpha = u16::from(pixel[3]);
        for i in 0..3 {
            rgb.push(
                ((u16::from(fg[i]) * alpha + u16::from(bg[i]) * (255 - alpha) + 127) / 255) as u8,
            );
        }
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, info.width, info.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header()?.write_image_data(&rgb)?;
    Ok(format!(
        "data:image/png;base64,{}",
        BASE64_STANDARD.encode(bytes)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decode(bytes: &[u8]) -> Vec<u8> {
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        pixels
    }

    #[test]
    fn themes_preserve_each_original_mask() {
        for (style, icons) in ["outline", "filled"].into_iter().zip(ICONS) {
            for (muted, source) in [false, true].into_iter().zip(icons) {
                let original = decode(source);
                for theme in ["light", "dark"] {
                    let uri = image(&json!({"style":style,"theme":theme}), muted).unwrap();
                    let output = decode(
                        &BASE64_STANDARD
                            .decode(uri.split_once(',').unwrap().1)
                            .unwrap(),
                    );
                    assert_eq!(output.len() / 3, original.len() / 4);
                    for (pixel, rgba) in output
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .zip(original.as_chunks::<4>().0)
                    {
                        let shade = if theme == "dark" {
                            rgba[3]
                        } else {
                            255 - rgba[3]
                        };
                        assert_eq!(*pixel, [shade; 3]);
                    }
                }
            }
        }
    }
}
