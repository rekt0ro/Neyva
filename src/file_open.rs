use std::collections::HashMap;
use std::path::PathBuf;

use crate::database::ScannedTrack;

pub(crate) fn fallback_track(path: PathBuf) -> ScannedTrack {
    let title = path
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Unknown track")
        .to_owned();
    let file_size_bytes = std::fs::metadata(&path).map_or(0, |metadata| metadata.len());

    ScannedTrack {
        path,
        title,
        artist: None,
        additional_artists: Vec::new(),
        album_artist: None,
        album: None,
        release_year: None,
        genres: Vec::new(),
        disc_number: None,
        track_number: None,
        duration_ms: None,
        sample_rate: None,
        channels: None,
        codec: None,
        bit_depth: None,
        file_size_bytes,
        modified_at_unix_ns: None,
    }
}

pub(crate) fn order_tracks(tracks: Vec<ScannedTrack>) -> Vec<ScannedTrack> {
    if tracks.len() < 2
        || tracks.iter().any(|track| {
            track
                .album
                .as_deref()
                .is_none_or(|album| album.trim().is_empty())
                || track
                    .album_artist
                    .as_deref()
                    .filter(|artist| !artist.trim().is_empty())
                    .or(track
                        .artist
                        .as_deref()
                        .filter(|artist| !artist.trim().is_empty()))
                    .is_none()
                || track.track_number.is_none()
        })
    {
        return tracks;
    }

    let mut groups = Vec::<((String, String), Vec<ScannedTrack>)>::new();
    let mut positions = HashMap::<(String, String), usize>::new();

    for track in tracks {
        let album = normalize(track.album.as_deref().unwrap_or_default());
        let artist = normalize(
            track
                .album_artist
                .as_deref()
                .filter(|artist| !artist.trim().is_empty())
                .or(track.artist.as_deref())
                .unwrap_or_default(),
        );
        let key = (artist, album);
        let position = *positions.entry(key.clone()).or_insert_with(|| {
            let position = groups.len();
            groups.push((key.clone(), Vec::new()));
            position
        });
        groups[position].1.push(track);
    }

    groups
        .into_iter()
        .flat_map(|(_, mut tracks)| {
            tracks.sort_by_key(|track| {
                (
                    track.disc_number.unwrap_or(1),
                    track.track_number.unwrap_or(u32::MAX),
                )
            });
            tracks
        })
        .collect()
}

fn normalize(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::database::ScannedTrack;

    use super::order_tracks;

    fn track(
        path: &str,
        artist: Option<&str>,
        album_artist: Option<&str>,
        album: Option<&str>,
        disc: Option<u32>,
        number: Option<u32>,
    ) -> ScannedTrack {
        ScannedTrack {
            path: PathBuf::from(path),
            title: path.to_owned(),
            artist: artist.map(str::to_owned),
            additional_artists: Vec::new(),
            album_artist: album_artist.map(str::to_owned),
            album: album.map(str::to_owned),
            release_year: None,
            genres: Vec::new(),
            disc_number: disc,
            track_number: number,
            duration_ms: Some(1_000),
            sample_rate: Some(44_100),
            channels: Some(2),
            codec: Some("FLAC".to_owned()),
            bit_depth: Some(16),
            file_size_bytes: 100,
            modified_at_unix_ns: None,
        }
    }

    #[test]
    fn fallback_metadata_keeps_the_file_path_and_uses_a_filename_title() {
        let track = super::fallback_track(PathBuf::from("unknown-track.flac"));

        assert_eq!(track.path, PathBuf::from("unknown-track.flac"));
        assert_eq!(track.title, "unknown-track");
        assert!(track.album.is_none());
        assert!(track.track_number.is_none());
    }

    #[test]
    fn sorts_a_selected_album_by_disc_then_track_number() {
        let ordered = order_tracks(vec![
            track(
                "track-4.flac",
                Some("Artist"),
                None,
                Some("Album"),
                Some(2),
                Some(2),
            ),
            track(
                "track-1.flac",
                Some("Artist"),
                None,
                Some("Album"),
                Some(1),
                Some(1),
            ),
            track(
                "track-3.flac",
                Some("Artist"),
                None,
                Some("Album"),
                Some(2),
                Some(1),
            ),
            track(
                "track-2.flac",
                Some("Artist"),
                None,
                Some("Album"),
                Some(1),
                Some(2),
            ),
        ]);

        let paths = ordered
            .into_iter()
            .map(|track| track.path)
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("track-1.flac"),
                PathBuf::from("track-2.flac"),
                PathBuf::from("track-3.flac"),
                PathBuf::from("track-4.flac"),
            ]
        );
    }

    #[test]
    fn groups_albums_in_the_order_they_first_appear() {
        let ordered = order_tracks(vec![
            track(
                "b-2.flac",
                Some("Artist B"),
                None,
                Some("Album B"),
                None,
                Some(2),
            ),
            track(
                "a-2.flac",
                Some("Artist A"),
                None,
                Some("Album A"),
                None,
                Some(2),
            ),
            track(
                "b-1.flac",
                Some("Artist B"),
                None,
                Some("Album B"),
                None,
                Some(1),
            ),
            track(
                "a-1.flac",
                Some("Artist A"),
                None,
                Some("Album A"),
                None,
                Some(1),
            ),
        ]);

        let paths = ordered
            .into_iter()
            .map(|track| track.path)
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("b-1.flac"),
                PathBuf::from("b-2.flac"),
                PathBuf::from("a-1.flac"),
                PathBuf::from("a-2.flac"),
            ]
        );
    }

    #[test]
    fn preserves_input_order_when_album_metadata_is_incomplete() {
        let ordered = order_tracks(vec![
            track(
                "track-2.flac",
                Some("Artist"),
                None,
                Some("Album"),
                None,
                Some(2),
            ),
            track("unknown.flac", None, None, None, None, None),
            track(
                "track-1.flac",
                Some("Artist"),
                None,
                Some("Album"),
                None,
                Some(1),
            ),
        ]);

        let paths = ordered
            .into_iter()
            .map(|track| track.path)
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("track-2.flac"),
                PathBuf::from("unknown.flac"),
                PathBuf::from("track-1.flac"),
            ]
        );
    }

    #[test]
    fn normalizes_album_and_artist_names_for_grouping() {
        let ordered = order_tracks(vec![
            track(
                "two.flac",
                Some(" Artist  Name "),
                None,
                Some(" Album "),
                None,
                Some(2),
            ),
            track(
                "one.flac",
                Some("artist name"),
                None,
                Some("album"),
                None,
                Some(1),
            ),
        ]);

        assert_eq!(ordered[0].path, PathBuf::from("one.flac"));
        assert_eq!(ordered[1].path, PathBuf::from("two.flac"));
    }
}
