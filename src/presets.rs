use crate::model::normalize_publish_url;

/// One platform the add form can fill in.
///
/// `url` is the ingest server without the stream key. It is `None` when the
/// platform issues a different server for each stream.
pub(crate) struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub url: Option<&'static str>,
    /// Shown on the server field when `url` is `None`.
    pub server_label: Option<&'static str>,
    pub key_label: &'static str,
}

/// YouTube, Twitch, Kick, X, LinkedIn, Facebook, then Custom.
pub(crate) fn all() -> &'static [Preset] {
    PRESETS
}

pub(crate) fn get(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

/// The server that will be stored, with the default port filled in.
pub(crate) fn normalized_url(preset: &Preset) -> Result<Option<String>, crate::model::ParseError> {
    preset.url.map(normalize_publish_url).transpose()
}

// Each `url` is the server only. The stream key is always a separate field.
static PRESETS: &[Preset] = &[
    // Primary YouTube RTMPS ingest. Studio's stream-URL lock shows this host
    // for the primary `live2` application (`a.rtmp.youtube.com` with the
    // secure name). The host presents a certificate for `*.rtmps.youtube.com`.
    // https://support.google.com/youtube/answer/10364924
    // https://developers.google.com/youtube/v3/live/guides/rtmps-ingestion
    Preset {
        id: "youtube",
        name: "YouTube",
        url: Some("rtmps://a.rtmps.youtube.com/live2"),
        server_label: None,
        key_label: "Stream key",
    },
    // Default secure ingest. `url_template_secure` with `{stream_key}` removed.
    // https://dev.twitch.tv/docs/video-broadcast/reference/ingest/
    // https://ingest.twitch.tv/ingests
    Preset {
        id: "twitch",
        name: "Twitch",
        url: Some("rtmps://ingest.global-contribute.live-video.net/app"),
        server_label: None,
        key_label: "Stream key",
    },
    // The creator dashboard issues a per-channel stream URL.
    // https://help.kick.com/en/articles/14994318-obs-or-streamlabs-not-connecting-to-kick
    Preset {
        id: "kick",
        name: "Kick",
        url: None,
        server_label: Some("Stream URL"),
        key_label: "Stream key",
    },
    // Media Studio creates a source and shows that source's RTMP URL and key.
    // https://studio.x.com
    Preset {
        id: "x",
        name: "X",
        url: None,
        server_label: Some("RTMP URL"),
        key_label: "Stream key",
    },
    // Media Studio issues an ingest URL per event.
    // https://www.linkedin.com/help/linkedin/answer/a564446
    Preset {
        id: "linkedin",
        name: "LinkedIn",
        url: None,
        server_label: Some("Ingest URL"),
        key_label: "Stream key",
    },
    // Server half of `secure_stream_url`. RTMPS is required.
    // https://developers.facebook.com/docs/live-video-api/getting-started
    // https://developers.facebook.com/blog/post/2019/04/16/live-video-uploads-rtmps/
    // Live Producer has also shown rtmps://live-api-s.facebook.com:443/rtmp/ .
    // That host presents a Meta certificate; the API doc names this server.
    Preset {
        id: "facebook",
        name: "Facebook",
        url: Some("rtmps://rtmp-api.facebook.com/rtmp/"),
        server_label: None,
        key_label: "Stream key",
    },
    // The user supplies the server URL.
    Preset {
        id: "custom",
        name: "Custom",
        url: None,
        server_label: Some("Server URL"),
        key_label: "Stream key",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_presets_are_rtmps_and_the_others_ask_for_a_server() {
        let ids = [
            "youtube", "twitch", "kick", "x", "linkedin", "facebook", "custom",
        ];
        assert_eq!(all().len(), ids.len());
        for (preset, id) in all().iter().zip(ids) {
            assert_eq!(preset.id, id);
            assert!(!preset.key_label.is_empty());
        }
        let youtube = normalized_url(get("youtube").unwrap()).unwrap().unwrap();
        assert_eq!(youtube, "rtmps://a.rtmps.youtube.com:443/live2");
        let twitch = normalized_url(get("twitch").unwrap()).unwrap().unwrap();
        assert_eq!(
            twitch,
            "rtmps://ingest.global-contribute.live-video.net:443/app"
        );
        let facebook = normalized_url(get("facebook").unwrap()).unwrap().unwrap();
        assert_eq!(facebook, "rtmps://rtmp-api.facebook.com:443/rtmp");
        for id in ["kick", "x", "linkedin", "custom"] {
            let preset = get(id).unwrap();
            assert!(preset.url.is_none());
            assert!(preset.server_label.is_some());
            assert!(normalized_url(preset).unwrap().is_none());
        }
        for id in ["youtube", "twitch", "facebook"] {
            let preset = get(id).unwrap();
            assert!(preset.server_label.is_none());
            let url = normalized_url(preset).unwrap().unwrap();
            assert!(url.starts_with("rtmps://"), "{url}");
            assert!(!url.contains("{stream_key}"), "{url}");
        }
    }
}
