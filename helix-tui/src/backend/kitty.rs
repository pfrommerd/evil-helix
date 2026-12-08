//! One editor-owned Kitty graphics placement, transmitted directly (also works over SSH).
use std::io::{self, Write};
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use helix_view::graphics::Rect;

#[derive(Debug, Clone)]
pub struct ImagePlacement {
    pub png: Arc<[u8]>,
    pub area: Rect,
}

impl PartialEq for ImagePlacement {
    fn eq(&self, other: &Self) -> bool {
        self.area == other.area && Arc::ptr_eq(&self.png, &other.png)
    }
}

const IMAGE_ID: u32 = 0x485850;

pub(super) fn write_image(mut out: impl Write, image: Option<&ImagePlacement>) -> io::Result<()> {
    // Uppercase I also releases the image data. Never delete another client's images.
    write!(out, "\x1b_Ga=d,d=I,i={IMAGE_ID},q=2\x1b\\")?;
    let Some(image) = image else { return Ok(()) };
    let area = image.area;
    write!(out, "\x1b[{};{}H", area.y + 1, area.x + 1)?;
    // Each 3072-byte chunk fits into one 4096-byte base64 payload without intermediate padding.
    let mut chunks = image.png.chunks(3072).peekable();
    let mut controls = format!(
        // Below text AND cells with explicit backgrounds. Commands, menus and
        // popups can now occlude just their own cells without deleting the image.
        "a=T,f=100,i={IMAGE_ID},c={},r={},C=1,z=-1073741825,",
        area.width, area.height
    );
    let mut encoded = [0; 4096];
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        write!(out, "\x1b_G{controls}q=2,m={more};")?;
        let len = STANDARD.encode_slice(chunk, &mut encoded).unwrap();
        out.write_all(&encoded[..len])?;
        out.write_all(b"\x1b\\")?;
        controls.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_chunk_transfer_round_trips() {
        let image = ImagePlacement {
            png: (0u8..=255).cycle().take(6145).collect(),
            area: Rect::new(31, 2, 10, 9),
        };
        let mut wire = Vec::new();
        write_image(&mut wire, Some(&image)).unwrap();
        let wire = String::from_utf8(wire).unwrap();
        let (_, transfer) = wire.split_once("\x1b[3;32H").unwrap();
        let mut bytes = Vec::new();
        let mut packets = transfer.split_terminator("\x1b\\").peekable();
        while let Some(packet) = packets.next() {
            let (controls, data) = packet
                .strip_prefix("\x1b_G")
                .unwrap()
                .split_once(';')
                .unwrap();
            if bytes.is_empty() {
                assert!(controls.contains("a=T,f=100"));
                assert!(controls.contains("c=10,r=9,C=1"));
                assert!(controls.contains("z=-1073741825,"));
            }
            assert!(data.len() <= 4096);
            assert!(controls.ends_with(if packets.peek().is_some() {
                "m=1"
            } else {
                "m=0"
            }));
            bytes.extend(STANDARD.decode(data).unwrap());
        }
        assert_eq!(bytes.as_slice(), image.png.as_ref());
    }
}
