use crate::{
    acquire::Selection,
    discovery::web,
    queue::Request,
    shop::{self, domain},
    sources::plain,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
pub(crate) struct Choice {
    pub source: String,
    pub label: String,
    pub detail: String,
    pub url: Option<String>,
    pub fetch: Option<Selection>,
}
impl Choice {
    /// Store searches and the original discovery page aren't acquisition offers.
    pub fn provider(&self) -> Option<&'static str> {
        if self.is_search() || self.key().is_empty() {
            None
        } else if self.source == "SC Free DL" {
            Some("SC Free DL")
        } else if self.soulseek() {
            Some("Soulseek")
        } else if self.fetch.is_some() {
            Some(if self.source == "Direct audio" {
                "Direct audio"
            } else {
                "SoundCloud"
            })
        } else if crate::bandcamp::canonical(self.key()).is_some() {
            Some("Bandcamp")
        } else if self.source == "Artist link" {
            Some("Artist link")
        } else {
            None
        }
    }

    pub fn soulseek(&self) -> bool {
        self.fetch
            .as_ref()
            .is_some_and(|s| crate::acquire::peer_file(&s.target).is_some())
    }
    pub fn is_search(&self) -> bool {
        matches!(self.source.as_str(), "Bandcamp" | "Beatport" | "Amazon")
            && [
                "https://bandcamp.com/search?",
                "https://www.beatport.com/search?",
                "https://www.amazon.com/s?",
            ]
            .iter()
            .any(|prefix| self.key().starts_with(prefix))
    }
    pub fn page(source: &str, label: &str, raw: &str) -> Self {
        Self {
            source: source.into(),
            label: plain(label),
            detail: plain(raw),
            url: web(raw),
            fetch: None,
        }
    }
    pub fn key(&self) -> &str {
        self.url
            .as_deref()
            .or_else(|| self.fetch.as_ref().map(|s| s.target.as_str()))
            .unwrap_or_default()
    }
}

pub(crate) fn soundcloud_cookies_configured() -> bool {
    #[cfg(test)]
    {
        false
    }
    #[cfg(not(test))]
    {
        rekord_ripper::paths::config_path(None)
            .ok()
            .and_then(|p| rekord_ripper::config::Config::load(&p).ok())
            .is_some_and(|cfg| {
                matches!(
                    rekord_ripper::acquire::soundcloud::Cookies::from_config(
                        &cfg.soundcloud.cookies_from_browser,
                        &cfg.soundcloud.cookies_file,
                    ),
                    rekord_ripper::acquire::soundcloud::Cookies::Browser(_)
                        | rekord_ripper::acquire::soundcloud::Cookies::File(_)
                )
            })
    }
}

pub fn choices(r: &Request) -> Vec<Choice> {
    choices_with_sc_auth(r, soundcloud_cookies_configured())
}

pub(crate) fn choices_with_sc_auth(r: &Request, sc_cookies: bool) -> Vec<Choice> {
    let mut list = Vec::new();
    let q = shop::query(r);
    let seconds = r.meta.as_ref().map_or(0, |m| m.seconds);
    if let Some(link) = r.artist_link()
        && crate::acquire::direct_name(link).is_some()
    {
        list.push(Choice {
            source: "Direct audio".into(),
            label: plain(&r.label()),
            detail: plain(link),
            url: None,
            fetch: Some(Selection {
                album: None,
                backups: vec![],
                target: link.into(),
                format: String::new(),
                duration: seconds,
            }),
        });
    }
    if r.sc_free_download() {
        list.push(Choice {
            source: "SC Free DL".into(),
            label: if sc_cookies {
                "Free original on SoundCloud · artist-enabled download".into()
            } else {
                "Free original on SoundCloud · open page to download (set SoundCloud cookies in Settings for auto-download)".into()
            },
            detail: plain(&r.item.url),
            url: web(&r.item.url),
            fetch: sc_cookies.then(|| Selection {
                album: None,
                backups: vec![],
                target: r.item.url.clone(),
                format: "original".into(),
                duration: seconds,
            }),
        });
    }
    if let Some(link) = r.artist_link() {
        list.push(Choice::page(
            "Artist link",
            &format!(
                "{} · {}",
                r.label(),
                if domain(link, "hypeddit.com") {
                    "Hypeddit · complete gate in browser"
                } else {
                    link
                }
            ),
            link,
        ));
    }
    let mut fallback = vec![];
    if let Some(o) = &r.offer {
        for h in &o.hits {
            let warning = if h.mismatch(seconds) {
                "≠ length · "
            } else {
                ""
            };
            let label = format!("{warning}{}", h.details());
            if h.backend == "bandcamp" {
                if list.iter().any(|c| c.key() == h.url) {
                    continue;
                }
                let mut c = Choice::page(
                    if h.kind == "album" {
                        "BC album"
                    } else {
                        "BC track"
                    },
                    &label,
                    &h.url,
                );
                if let Some(formats) = &h.formats {
                    let preferred = shop::PREFERRED_FORMATS
                        .into_iter()
                        .filter(|f| formats.iter().any(|s| s == f))
                        .collect::<Vec<_>>();
                    if !preferred.is_empty() {
                        c.detail = format!("{} · {}", c.detail, preferred.join(" / "));
                    }
                }
                list.push(c);
            } else if h.backend == "soulseek" || (h.backend == "soundcloud" && !shop::direct_sc(r))
            {
                let slsk = h.backend == "soulseek";
                if !slsk && h.artist_original {
                    list.push(Choice {
                        source: "SC Free DL".into(),
                        label: if sc_cookies {
                            format!("{label} · Free original on SoundCloud")
                        } else {
                            format!("{label} · Free original on SoundCloud (open page or set SoundCloud cookies in Settings)")
                        },
                        detail: plain(&h.url),
                        url: web(&h.url),
                        fetch: sc_cookies.then(|| Selection {
                            album: None,
                            backups: vec![],
                            target: h.item_ref.clone(),
                            format: "original".into(),
                            duration: h.duration_secs.unwrap_or_default(),
                        }),
                    });
                    continue;
                }
                let mut c = Choice {
                    source: if slsk {
                        format!("Slsk {}", h.format())
                    } else {
                        "SC fallback".into()
                    },
                    label,
                    detail: plain(&h.url),
                    url: None,
                    fetch: Some(Selection {
                        album: None,
                        backups: vec![],
                        target: h.item_ref.clone(),
                        format: if slsk {
                            h.format().into()
                        } else {
                            String::new()
                        },
                        duration: h.duration_secs.unwrap_or_default(),
                    }),
                };
                if slsk {
                    if let Some(s) = &mut c.fetch {
                        s.refresh_backups(r)
                    }
                    list.push(c)
                } else {
                    fallback.push(c)
                }
            }
        }
    }
    if !q.is_empty() && !q.contains("://") {
        for (name, base, param) in [
            ("Bandcamp", "https://bandcamp.com/search", "q"),
            ("Beatport", "https://www.beatport.com/search", "q"),
            ("Amazon", "https://www.amazon.com/s?i=digital-music", "k"),
        ] {
            list.push(Choice::page(
                name,
                &format!("Search in browser for {q}"),
                &shop::store_search(base, param, &q),
            ));
        }
    }
    if shop::direct_sc(r) {
        list.push(Choice {
            source: "SC fallback".into(),
            label: "Fetch original SoundCloud link · may be lossy".into(),
            detail: plain(&r.item.url),
            url: None,
            fetch: Some(Selection {
                album: None,
                backups: vec![],
                target: r.item.url.clone(),
                format: String::new(),
                duration: seconds,
            }),
        });
    }
    list.extend(fallback);
    list.push(Choice::page(
        "Source",
        "Open original discovery",
        &r.item.url,
    ));
    list
}
