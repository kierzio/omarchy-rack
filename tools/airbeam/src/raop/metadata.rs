//! DMAP track metadata sent by `SET_PARAMETER`.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Track {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

pub fn parse_dmap(data: &[u8]) -> Track {
    let mut track = Track::default();
    walk(data, &mut track, 0);
    track
}

fn walk(mut data: &[u8], track: &mut Track, depth: u8) {
    while data.len() >= 8 {
        let tag = &data[..4];
        let len = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
        let Some(value) = data[8..].get(..len) else { return };
        let text = || Some(String::from_utf8_lossy(value).into_owned()).filter(|s| !s.is_empty());
        match tag {
            b"mlit" if depth < 4 => walk(value, track, depth + 1),
            b"minm" => track.title = text(),
            b"asar" => track.artist = text(),
            b"asal" => track.album = text(),
            _ => {}
        }
        data = &data[8 + len..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(name: &str, value: &[u8]) -> Vec<u8> {
        [name.as_bytes(), &(value.len() as u32).to_be_bytes(), value].concat()
    }

    #[test]
    fn nested_tags_and_truncation() {
        let inner = [tag("minm", b"Song"), tag("asar", b"Band"), tag("asal", b"LP")].concat();
        let data = tag("mlit", &inner);
        let t = parse_dmap(&data);
        assert_eq!((t.title.as_deref(), t.artist.as_deref(), t.album.as_deref()), (Some("Song"), Some("Band"), Some("LP")));
        for cut in 0..data.len() {
            parse_dmap(&data[..cut]);
        }
    }
}
