use std::{borrow::Cow, collections::HashMap, sync::Mutex};
use url::Url;

use crate::network::protocols::smb;

const SESSION_FRAGMENT_PREFIX: &str = "soia-smb-session=";

#[derive(Default)]
pub(crate) struct DirectSmbSources {
    open_urls: Mutex<HashMap<String, String>>,
}

impl DirectSmbSources {
    /// Keep credentials for a pasted SMB link in memory so local playback and casting can use
    /// the same authentication without writing it into history, playlists, or frontend events.
    pub(crate) fn protect_key<'a>(&self, source: &'a str) -> Result<Cow<'a, str>, String> {
        if smb::direct_url_userinfo(source).is_none() {
            return Ok(Cow::Borrowed(source));
        }
        let mut url = parse_direct_url(source)?;
        let open_url = smb::direct_open_url(source, &url);
        url.set_password(None).map_err(|_| "Invalid SMB URL".to_string())?;
        url.set_username("").map_err(|_| "Invalid SMB URL".to_string())?;

        let mut open_urls = self.open_urls.lock().map_err(|_| "SMB links are unavailable".to_string())?;
        if let Some((key, _)) = open_urls.iter().find(|(_, value)| **value == open_url) {
            return Ok(Cow::Owned(key.clone()));
        }
        url.set_fragment(Some(&format!("{SESSION_FRAGMENT_PREFIX}{}", uuid::Uuid::new_v4())));
        let key = url.to_string();
        open_urls.insert(key.clone(), open_url);
        Ok(Cow::Owned(key))
    }

    pub(super) fn lookup(&self, key: &Url) -> Result<Option<String>, String> {
        if !is_session_url(key) {
            return Ok(None);
        }
        let open_urls = self.open_urls.lock().map_err(|_| "SMB links are unavailable".to_string())?;
        open_urls.get(key.as_str()).cloned().map(Some).ok_or_else(|| {
            "Credentials for this SMB link are no longer available. Reopen the original SMB URL.".to_string()
        })
    }
}

pub(super) fn parse_direct_url(source: &str) -> Result<Url, String> {
    Url::parse(source.trim())
        .ok()
        .filter(|url| url.scheme() == "smb" && url.has_host())
        .ok_or_else(|| "Invalid SMB URL".to_string())
}

fn is_session_url(url: &Url) -> bool {
    url.fragment().and_then(|value| value.strip_prefix(SESSION_FRAGMENT_PREFIX))
        .is_some_and(|value| uuid::Uuid::parse_str(value).is_ok())
}

pub(super) fn public_url(mut url: Url) -> String {
    if is_session_url(&url) {
        url.set_fragment(None);
    }
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_links_keep_authentication_out_of_public_keys() {
        let sources = DirectSmbSources::default();
        let source = "smb://WORKGROUP;fixture:p;@%25@nas.test/media/video.mkv";
        let key = sources.protect_key(source).unwrap();
        assert_eq!(sources.protect_key(source).unwrap(), key);
        assert!(!key.contains("fixture"));
        assert!(!key.contains('@'));
        assert_ne!(sources.protect_key("smb://fixture:other@nas.test/media/video.mkv").unwrap(), key);

        let url = parse_direct_url(&key).unwrap();
        assert_eq!(public_url(url.clone()), "smb://nas.test/media/video.mkv");
        assert_eq!(sources.lookup(&url).unwrap().unwrap(), "smb://WORKGROUP;fixture:p%3B%40%25@nas.test/media/video.mkv");
        assert!(DirectSmbSources::default().lookup(&url).is_err());
        assert!(sources.lookup(&parse_direct_url(&key.replace("video.mkv", "other.mkv")).unwrap()).is_err());
    }

    #[test]
    fn explicit_anonymous_link_has_its_own_key() {
        let sources = DirectSmbSources::default();
        let bare = "smb://nas.test/media/video.mkv";
        assert_eq!(sources.protect_key(bare).unwrap(), bare);
        let key = sources.protect_key("smb://:@nas.test/media/video.mkv").unwrap();
        assert_ne!(key, bare);
        assert_eq!(sources.lookup(&parse_direct_url(&key).unwrap()).unwrap().as_deref(), Some(bare));
    }
}
