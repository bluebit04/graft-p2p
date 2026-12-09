//! Split from the former monolithic `p2p.rs`.
use super::*;

impl Node {
    /// Scan local pins for playable video manifests (gateway library).
    pub async fn catalog(&self) -> Result<Vec<CatalogItem>> {
        use crate::manifest::{ContentKind, HlsManifest};
        let pins = self.storage.list_pins()?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for pin in pins {
            let Ok(hash) = pin.hash.parse::<Hash>() else {
                continue;
            };
            if !seen.insert(pin.hash.clone()) {
                continue;
            }
            let Ok(bytes) = self.storage.get_bytes(hash).await else {
                continue;
            };
            if bytes.len() > 256 * 1024 || bytes.is_empty() || bytes[0] != b'{' {
                continue;
            }
            if let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
                && (!m.segments.is_empty() || matches!(m.kind, ContentKind::VideoHls))
            {
                let vid = if m.video_id.is_empty() {
                    None
                } else {
                    Some(m.video_id.clone())
                };
                let blocked = vid
                    .as_ref()
                    .map(|id| !self.vanguard.lock_safe().state(id).allows_playback())
                    .unwrap_or(false);
                let title = if !m.title.is_empty() {
                    m.title.clone()
                } else {
                    vid.as_deref()
                        .map(|id| format!("Video {}", short_id(id)))
                        .unwrap_or_else(|| format!("Video {}", short_id(&pin.hash)))
                };
                out.push(CatalogItem {
                    kind: "video".into(),
                    manifest_hash: pin.hash.clone(),
                    video_id: vid,
                    content_id: None,
                    title: Some(title),
                    segment_count: Some(m.segments.len()),
                    file_count: None,
                    blocked,
                });
            }
        }
        // Stable order by hash.
        out.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                .reverse()
                .then_with(|| a.manifest_hash.cmp(&b.manifest_hash))
        });
        Ok(out)
    }

    pub(crate) fn moderation_label(&self, id: &str) -> String {
        let st = self.vanguard.lock_safe().state(id);
        if st.is_revoked() {
            "revoked".into()
        } else if st.is_paused() {
            "paused".into()
        } else {
            "active".into()
        }
    }

    pub fn is_pinned_id(&self, id: &str) -> bool {
        !self.unpinned.lock_safe().contains(id)
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) {
        let mut set = self.unpinned.lock_safe();
        if pinned {
            set.remove(id);
        } else {
            set.insert(id.to_string());
        }
    }

    /// Media feed: local pins ∪ remembered announces.
    pub async fn feed(&self, q: &str, kind: &str) -> Result<Vec<FeedItem>> {
        use crate::manifest::{ContentKind, HlsManifest};
        let q = q.trim().to_ascii_lowercase();
        let mut by_id: HashMap<String, FeedItem> = HashMap::new();
        let peer_count = self.known_peers.lock_safe().len().max(1);

        let pins = self.storage.list_pins()?;
        for pin in pins {
            let Ok(hash) = pin.hash.parse::<Hash>() else {
                continue;
            };
            let Ok(bytes) = self.storage.get_bytes(hash).await else {
                continue;
            };
            if bytes.len() > 256 * 1024 || bytes.is_empty() || bytes[0] != b'{' {
                continue;
            }
            if let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes) {
                if m.segments.is_empty() && !matches!(m.kind, ContentKind::VideoHls) {
                    continue;
                }
                if m.video_id.is_empty() {
                    continue;
                }
                let title = if m.title.is_empty() {
                    format!("Video {}", short_id(&m.video_id))
                } else {
                    m.title.clone()
                };
                by_id.insert(
                    m.video_id.clone(),
                    FeedItem {
                        id: m.video_id.clone(),
                        kind: "video".into(),
                        manifest_hash: pin.hash.clone(),
                        title,
                        description: m.description.clone(),
                        creator_pubkey: m.creator_pubkey.clone(),
                        peer_count,
                        moderation_state: self.moderation_label(&m.video_id),
                        pinned: self.is_pinned_id(&m.video_id),
                        thumbnail_hash: m.thumbnail_hash.clone(),
                        duration_secs: m.duration_secs,
                        created_at_ms: m.created_at_ms,
                    },
                );
            }
        }

        let announces: Vec<_> = self
            .content_announces
            .lock_safe()
            .values()
            .cloned()
            .collect();
        for ann in announces {
            by_id.entry(ann.content_id.clone()).or_insert(FeedItem {
                id: ann.content_id.clone(),
                kind: ann.kind.clone(),
                manifest_hash: ann.manifest_hash.clone(),
                title: ann.title.clone(),
                description: String::new(),
                creator_pubkey: ann.creator_pubkey.clone(),
                peer_count,
                moderation_state: self.moderation_label(&ann.content_id),
                pinned: self.is_pinned_id(&ann.content_id),
                thumbnail_hash: None,
                duration_secs: None,
                created_at_ms: ann.created_at_ms,
            });
        }

        let mut out: Vec<FeedItem> = by_id.into_values().collect();
        out.retain(|item| {
            let kind_ok = match kind {
                "video" => item.kind == "video",
                "pinned" => item.pinned,
                _ => true,
            };
            if !kind_ok {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            item.title.to_ascii_lowercase().contains(&q)
                || item.id.to_ascii_lowercase().contains(&q)
                || item.description.to_ascii_lowercase().contains(&q)
                || item.creator_pubkey.to_ascii_lowercase().contains(&q)
        });
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        Ok(out)
    }

    pub async fn find_hls_manifest(
        &self,
        video_id: &str,
    ) -> Result<Option<(String, crate::manifest::HlsManifest)>> {
        use crate::manifest::{ContentKind, HlsManifest};
        let pins = self.storage.list_pins()?;
        for pin in pins {
            let Ok(hash) = pin.hash.parse::<Hash>() else {
                continue;
            };
            let Ok(bytes) = self.storage.get_bytes(hash).await else {
                continue;
            };
            if bytes.len() > 256 * 1024 || bytes.is_empty() || bytes[0] != b'{' {
                continue;
            }
            let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes) else {
                continue;
            };
            if (matches!(m.kind, ContentKind::VideoHls) || !m.segments.is_empty())
                && (m.video_id == video_id || pin.hash == video_id)
            {
                return Ok(Some((pin.hash, m)));
            }
        }
        // Try as manifest hash directly (local).
        if let Ok(hash) = video_id.parse::<Hash>()
            && let Ok(bytes) = self.storage.get_bytes(hash).await
            && let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
        {
            return Ok(Some((video_id.to_string(), m)));
        }
        // Swarm: resolve via content announce + fetch manifest blob (relay-aware).
        let announced = self
            .content_announces
            .lock_safe()
            .get(video_id)
            .map(|a| a.manifest_hash.clone());
        if let Some(mh) = announced
            && let Ok(hash) = mh.parse::<Hash>()
            && let Ok(bytes) = self.get_or_fetch_blob(hash).await
            && let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
            && (m.video_id == video_id
                || matches!(m.kind, ContentKind::VideoHls)
                || !m.segments.is_empty())
        {
            return Ok(Some((mh, m)));
        }
        Ok(None)
    }

    /// Decrypt HLS segment for local gateway playback.
    pub async fn serve_video_segment(
        &self,
        video_id: &str,
        segment_name: &str,
    ) -> Result<(Bytes, &'static str)> {
        use crate::manifest::{decrypt_segment, parse_hash_hex, segment_nonce};
        if !self.playback_allowed(video_id) {
            bail!("playback paused or revoked");
        }
        let (_mh, manifest) = self
            .find_hls_manifest(video_id)
            .await?
            .context("video manifest not found")?;
        let (idx, seg) = manifest
            .segments
            .iter()
            .enumerate()
            .find(|(_, s)| s.name == segment_name || s.hash == segment_name)
            .map(|(i, s)| (i, s.clone()))
            .context("segment not in manifest")?;

        if !manifest.encrypted {
            let hash = Hash::from_bytes(parse_hash_hex(&seg.hash)?);
            let bytes = self.get_or_fetch_blob(hash).await?;
            return Ok((bytes, "video/mp2t"));
        }

        let capsule = self.load_capsule(&manifest).await?;
        let key = self.content_key(&capsule).await?;
        let hash = Hash::from_bytes(parse_hash_hex(&seg.hash)?);
        let cipher = self.get_or_fetch_blob(hash).await?;
        let nonce = if idx < capsule.segment_nonces.len() {
            capsule.segment_nonces[idx]
        } else {
            segment_nonce(&capsule.nonce_seed, idx as u32)
        };
        let plain = decrypt_segment(&key, &nonce, &cipher)?;
        Ok((Bytes::from(plain), "video/mp2t"))
    }

    pub async fn serve_video_playlist(&self, video_id: &str) -> Result<String> {
        if !self.playback_allowed(video_id) {
            bail!("playback paused or revoked");
        }
        let (_mh, manifest) = self
            .find_hls_manifest(video_id)
            .await?
            .context("video manifest not found")?;
        let target = manifest
            .segments
            .iter()
            .filter_map(|s| s.duration)
            .fold(manifest.segment_duration, f64::max)
            .ceil()
            .max(1.0) as u32;
        let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-INDEPENDENT-SEGMENTS\n");
        out.push_str(&format!(
            "#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n"
        ));
        for seg in &manifest.segments {
            let dur = seg.duration.unwrap_or(manifest.segment_duration);
            out.push_str(&format!(
                "#EXTINF:{dur:.3},\n/graft/{video_id}/{}\n",
                seg.name
            ));
        }
        out.push_str("#EXT-X-ENDLIST\n");
        Ok(out)
    }

    pub async fn serve_thumbnail(&self, video_id: &str) -> Result<(Bytes, &'static str)> {
        use crate::manifest::{decrypt_segment, parse_hash_hex, segment_nonce};
        if !self.playback_allowed(video_id) {
            bail!("playback paused or revoked");
        }
        let (_mh, manifest) = self
            .find_hls_manifest(video_id)
            .await?
            .context("video not found")?;
        let th = manifest.thumbnail_hash.as_deref().context("no thumbnail")?;
        let hash = Hash::from_bytes(parse_hash_hex(th)?);
        let bytes = self.get_or_fetch_blob(hash).await?;
        if !manifest.encrypted {
            return Ok((bytes, "image/jpeg"));
        }
        let capsule = self.load_capsule(&manifest).await?;
        let key = self.content_key(&capsule).await?;
        let idx = manifest.segments.len();
        let nonce = if idx < capsule.segment_nonces.len() {
            capsule.segment_nonces[idx]
        } else {
            segment_nonce(&capsule.nonce_seed, idx as u32)
        };
        let plain = decrypt_segment(&key, &nonce, &bytes)?;
        Ok((Bytes::from(plain), "image/jpeg"))
    }

    pub async fn item_detail(&self, id: &str, show_hidden: bool) -> Result<ItemDetail> {
        let local_pk = hex::encode(self.endpoint().secret_key().public().as_bytes());

        if let Some((mh, m)) = self.find_hls_manifest(id).await? {
            let (comments, _hides) = self.comments.list_for_video(&m.video_id)?;
            let tree = build_comment_tree(&self.comments, &comments, show_hidden);
            let title = if m.title.is_empty() {
                format!("Video {}", short_id(&m.video_id))
            } else {
                m.title.clone()
            };
            return Ok(ItemDetail {
                id: m.video_id.clone(),
                kind: "video".into(),
                manifest_hash: mh,
                title,
                description: m.description.clone(),
                tags: m.tags.clone(),
                creator_pubkey: m.creator_pubkey.clone(),
                moderation_state: self.moderation_label(&m.video_id),
                pinned: self.is_pinned_id(&m.video_id),
                playback_allowed: self.playback_allowed(&m.video_id),
                thumbnail_hash: m.thumbnail_hash.clone(),
                duration_secs: m.duration_secs,
                created_at_ms: m.created_at_ms,
                segment_count: m.segments.len(),
                comments: tree,
                is_vanguard: self.is_vanguard,
                is_creator: !m.creator_pubkey.is_empty() && m.creator_pubkey == local_pk,
            });
        }

        // Announced-only stub.
        if let Some(ann) = self.content_announces.lock_safe().get(id).cloned() {
            return Ok(ItemDetail {
                id: ann.content_id.clone(),
                kind: ann.kind,
                manifest_hash: ann.manifest_hash,
                title: ann.title,
                description: String::new(),
                tags: vec![],
                creator_pubkey: ann.creator_pubkey,
                moderation_state: self.moderation_label(id),
                pinned: self.is_pinned_id(id),
                playback_allowed: self.playback_allowed(id),
                thumbnail_hash: None,
                duration_secs: None,
                created_at_ms: ann.created_at_ms,
                segment_count: 0,
                comments: vec![],
                is_vanguard: self.is_vanguard,
                is_creator: false,
            });
        }
        bail!("item not found: {id}");
    }

    pub async fn post_comment(
        &self,
        video_id: &str,
        body: String,
        parent_msg_hash: Option<[u8; 32]>,
    ) -> Result<String> {
        use crate::comments::{Comment, CommentMsg, comment_hash, sign_comment};
        let secret = self.endpoint().secret_key().clone();
        let c = sign_comment(
            &secret,
            Comment {
                video_id: video_id.to_string(),
                parent_msg_hash: parent_msg_hash.unwrap_or([0u8; 32]),
                ts_ms: crate::manifest::now_ms(),
                author_pubkey: [0u8; 32],
                body,
                sig: Vec::new(),
            },
        );
        let hash = self.comments.insert_comment(&c)?;
        let peers: Vec<_> = self
            .peer_addrs
            .lock_safe()
            .values()
            .take(5)
            .cloned()
            .collect();
        for peer in peers {
            let _ =
                crate::comments::send_comment(self.endpoint(), peer, CommentMsg::Post(c.clone()))
                    .await;
        }
        let _ = comment_hash(&c);
        Ok(hex::encode(hash))
    }

    pub async fn hide_comment(&self, video_id: &str, msg_hash_hex: &str) -> Result<()> {
        use crate::comments::{CommentMsg, sign_hide};
        let detail = self.item_detail(video_id, true).await?;
        let local_pk = hex::encode(self.endpoint().secret_key().public().as_bytes());
        if !detail.is_creator && detail.creator_pubkey != local_pk {
            bail!("only creator can hide comments");
        }
        let bytes = crate::util::parse_hex32(msg_hash_hex).context("bad msg_hash")?;
        let t = sign_hide(self.endpoint().secret_key(), bytes);
        self.comments.hide(&t)?;
        let peers: Vec<_> = self
            .peer_addrs
            .lock_safe()
            .values()
            .take(5)
            .cloned()
            .collect();
        for peer in peers {
            let _ =
                crate::comments::send_comment(self.endpoint(), peer, CommentMsg::Hide(t.clone()))
                    .await;
        }
        Ok(())
    }

    pub async fn vote_comment(&self, msg_hash_hex: &str, action: &str) -> Result<()> {
        use crate::comments::{CommentMsg, sign_spam, sign_upvote};
        let hash = crate::util::parse_hex32(msg_hash_hex).context("bad msg_hash")?;
        let secret = self.endpoint().secret_key().clone();
        let weight = self
            .ledger
            .flag_weight(&self.endpoint_id().to_string(), self.max_debt_bytes)
            .unwrap_or(0.5)
            .max(0.1);
        let ts = crate::manifest::now_ms();
        let peers: Vec<_> = self
            .peer_addrs
            .lock_safe()
            .values()
            .take(5)
            .cloned()
            .collect();
        match action {
            "upvote" => {
                let u = sign_upvote(&secret, hash, weight, ts);
                self.comments.record_upvote(&u)?;
                for peer in peers {
                    let _ = crate::comments::send_comment(
                        self.endpoint(),
                        peer,
                        CommentMsg::Vote(u.clone()),
                    )
                    .await;
                }
            }
            "flag_spam" => {
                let s = sign_spam(&secret, hash, weight, ts);
                self.comments.record_spam(&s)?;
                for peer in peers {
                    let _ = crate::comments::send_comment(
                        self.endpoint(),
                        peer,
                        CommentMsg::Spam(s.clone()),
                    )
                    .await;
                }
            }
            _ => bail!("action must be upvote or flag_spam"),
        }
        Ok(())
    }

    pub async fn cast_vanguard(&self, video_id: &str, action: &str) -> Result<()> {
        if !self.is_vanguard {
            bail!("node is not a vanguard");
        }
        let kind = match action {
            "pause" => crate::whisper::ModKindWire::Pause,
            "unpause" => crate::whisper::ModKindWire::Unpause,
            "revoke" => crate::whisper::ModKindWire::Revoke,
            _ => bail!("action must be pause|unpause|revoke"),
        };
        let seq = self
            .vanguard
            .lock_safe()
            .state(video_id)
            .seq()
            .saturating_add(1);
        let (signer, sig) = crate::whisper::sign_moderation(
            self.endpoint().secret_key(),
            kind,
            video_id.into(),
            seq,
        );
        let receipt = crate::whisper::ModerationReceipt {
            kind,
            video_id: video_id.to_string(),
            seq,
            signer_ids: vec![signer],
            sigs: vec![sig],
        };
        self.fanout_moderation(receipt).await
    }

    /// Resolve content id → blob hashes that belong to the item (manifest + media).
    pub(crate) fn parse_blob_hash(hex: &str) -> Option<Hash> {
        use crate::manifest::parse_hash_hex;
        hex.parse::<Hash>()
            .ok()
            .or_else(|| parse_hash_hex(hex).ok().map(Hash::from_bytes))
    }

    pub(crate) async fn resolve_hash_size(&self, hex: &str, fetch: bool) -> Option<(Hash, u64)> {
        let h = Self::parse_blob_hash(hex)?;
        if let Ok(Some(sz)) = self.storage.pinned_size(h) {
            return Some((h, sz));
        }
        if let Ok(bytes) = self.storage.get_bytes(h).await {
            return Some((h, bytes.len() as u64));
        }
        if fetch && let Ok(bytes) = self.get_or_fetch_blob(h).await {
            let sz = bytes.len() as u64;
            let _ = self.storage.pin(h, sz);
            return Some((h, sz));
        }
        None
    }

    pub(crate) async fn content_blob_hashes(&self, id: &str, fetch: bool) -> Result<Vec<(Hash, u64)>> {
        use crate::manifest::HlsManifest;
        let mut out: Vec<(Hash, u64)> = Vec::new();
        let push = |out: &mut Vec<(Hash, u64)>, pair: Option<(Hash, u64)>| {
            if let Some(p) = pair
                && !out.iter().any(|(h, _)| *h == p.0)
            {
                out.push(p);
            }
        };

        if let Ok(Some((mh, m))) = self.find_hls_manifest(id).await {
            push(&mut out, self.resolve_hash_size(&mh, fetch).await);
            if let Some(th) = m.thumbnail_hash.as_deref() {
                push(&mut out, self.resolve_hash_size(th, fetch).await);
            }
            if let Some(cap) = m.key_capsule_hash.as_deref() {
                push(&mut out, self.resolve_hash_size(cap, fetch).await);
            }
            for seg in &m.segments {
                push(&mut out, self.resolve_hash_size(&seg.hash, fetch).await);
            }
            if !out.is_empty() {
                return Ok(out);
            }
        }

        let mh = self
            .content_announces
            .lock_safe()
            .get(id)
            .map(|a| a.manifest_hash.clone());
        if let Some(mh) = mh
            && let Some((hash, sz)) = self.resolve_hash_size(&mh, fetch).await
        {
            out.push((hash, sz));
            if let Ok(bytes) = self.storage.get_bytes(hash).await
                && let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
            {
                if let Some(th) = m.thumbnail_hash.as_deref() {
                    push(&mut out, self.resolve_hash_size(th, fetch).await);
                }
                if let Some(cap) = m.key_capsule_hash.as_deref() {
                    push(&mut out, self.resolve_hash_size(cap, fetch).await);
                }
                for seg in &m.segments {
                    push(&mut out, self.resolve_hash_size(&seg.hash, fetch).await);
                }
            }
        }
        Ok(out)
    }

    /// Pin content blobs into the FsStore quota ledger (fetch missing as needed).
    pub async fn storage_pin_content(&self, id: &str) -> Result<StoragePinResult> {
        let hashes = self.content_blob_hashes(id, true).await?;
        if hashes.is_empty() {
            bail!("no local/remote blobs resolved for content {id}");
        }
        let mut n = 0usize;
        for (h, sz) in &hashes {
            self.storage.pin(*h, *sz)?;
            n += 1;
        }
        self.set_pinned(id, true);
        Ok(StoragePinResult {
            id: id.to_string(),
            storage_pinned: true,
            pinned_hashes: n,
            used_bytes: self.storage.used_bytes()?,
            quota_bytes: self.storage.quota_bytes(),
        })
    }

    /// Unpin content blobs from the FsStore quota ledger.
    pub async fn storage_unpin_content(&self, id: &str) -> Result<StoragePinResult> {
        let hashes = self.content_blob_hashes(id, false).await?;
        let mut n = 0usize;
        for (h, _) in &hashes {
            self.storage.unpin(*h)?;
            n += 1;
        }
        self.set_pinned(id, false);
        Ok(StoragePinResult {
            id: id.to_string(),
            storage_pinned: false,
            pinned_hashes: n,
            used_bytes: self.storage.used_bytes()?,
            quota_bytes: self.storage.quota_bytes(),
        })
    }

    pub async fn library_snapshot(&self) -> Result<LibrarySnapshot> {
        let feed = self.feed("", "all").await?;
        let mut items = Vec::new();
        for it in feed {
            let hashes = self
                .content_blob_hashes(&it.id, false)
                .await
                .unwrap_or_default();
            let size: u64 = hashes.iter().map(|(_, s)| *s).sum();
            let storage_pinned = if let Ok(h) = it.manifest_hash.parse::<Hash>() {
                self.storage.is_pinned(h).unwrap_or(false)
            } else {
                !hashes.is_empty()
                    && hashes
                        .iter()
                        .all(|(h, _)| self.storage.is_pinned(*h).unwrap_or(false))
            };
            items.push(LibraryItem {
                id: it.id.clone(),
                kind: it.kind.clone(),
                title: it.title.clone(),
                manifest_hash: it.manifest_hash.clone(),
                size_bytes: size,
                storage_pinned,
                feed_pinned: it.pinned,
            });
        }
        items.sort_by(|a, b| a.title.cmp(&b.title));
        Ok(LibrarySnapshot {
            used_bytes: self.storage.used_bytes()?,
            quota_bytes: self.storage.quota_bytes(),
            items,
        })
    }

    /// Playback allowed if Active and (optionally) lease verifies.
    pub fn playback_allowed(&self, video_id: &str) -> bool {
        let st = self.vanguard.lock_safe().state(video_id);
        if !st.allows_playback() {
            sim_info!("sim_event pause_playback_blocked video={video_id}");
            return false;
        }
        true
    }

    /// Fetch, verify and bind-check the key capsule named by `manifest`.
    pub(crate) async fn load_capsule(
        &self,
        manifest: &crate::manifest::HlsManifest,
    ) -> Result<crate::manifest::KeyCapsule> {
        use crate::manifest::{KeyCapsule, parse_hash_hex, verify_capsule};
        let capsule_hex = manifest
            .key_capsule_hash
            .as_deref()
            .context("missing key capsule")?;
        let capsule_hash = Hash::from_bytes(parse_hash_hex(capsule_hex)?);
        let capsule_bytes = self.get_or_fetch_blob(capsule_hash).await?;
        let capsule: KeyCapsule =
            serde_json::from_slice(&capsule_bytes).context("decode KeyCapsule")?;
        verify_capsule(&capsule)?;
        if capsule.video_id != manifest.video_id {
            bail!("capsule belongs to a different video");
        }
        let creator_hex = hex::encode(capsule.creator_pubkey);
        if !manifest.creator_pubkey.is_empty() && manifest.creator_pubkey != creator_hex {
            bail!("manifest creator does not match capsule creator");
        }
        Ok(capsule)
    }

    /// Content key for `capsule`: from the in-memory lease cache while the
    /// lease is valid, otherwise reconstructed from escrow holders' shares.
    pub(crate) async fn content_key(&self, capsule: &crate::manifest::KeyCapsule) -> Result<[u8; 32]> {
        let cached = |this: &Self| {
            let now = crate::manifest::now_ms();
            this.key_cache
                .lock_safe()
                .get(&capsule.video_id)
                .filter(|(_, exp)| *exp > now)
                .map(|(k, _)| *k)
        };
        if let Some(key) = cached(self) {
            return Ok(key);
        }
        let _guard = self.key_fetch.lock().await;
        if let Some(key) = cached(self) {
            return Ok(key);
        }
        let directory = Arc::new(PeerDirectory {
            peer_addrs: self.peer_addrs.clone(),
            tickets: self.vanguard_tickets.clone(),
        });
        let (key, exp) =
            lease::acquire_content_key(self.endpoint(), &self.vanguard, directory, capsule).await?;
        let mut cache = self.key_cache.lock_safe();
        let now = crate::manifest::now_ms();
        cache.retain(|_, (_, e)| *e > now);
        cache.insert(capsule.video_id.clone(), (key, exp));
        Ok(key)
    }

    pub fn heal_allowed_for_hash(&self, hash: &[u8; 32]) -> bool {
        let vg = self.vanguard.lock_safe();
        if let Some(vid) = vg.video_for_hash(hash) {
            return vg.state(&vid).allows_heal();
        }
        true
    }

    /// GC ciphertext after revoke.
    pub async fn gc_revoked(&self, video_id: &str) -> Result<()> {
        let hashes = self.vanguard.lock_safe().ciphertext_hashes(video_id);
        for h in hashes {
            let _ = self.storage.delete_blob(Hash::from_bytes(h)).await;
        }
        Ok(())
    }

}
