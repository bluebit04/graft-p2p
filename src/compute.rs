//! Distributed ffmpeg HLS transcode jobs over `/graft/compute/1`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::{
    Endpoint, EndpointAddr,
    address_lookup::memory::MemoryLookup,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_blobs::{Hash, store::fs::FsStore};
use iroh_tickets::endpoint::EndpointTicket;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    escrow::{self, EscrowShare},
    manifest::{
        self, CIPHER_XCHACHA, ContentKind, KeyCapsule, encrypt_segment, random_nonce_seed,
        segment_nonce, sign_capsule,
    },
    reciprocity::ReciprocityLedger,
    storage::BlobStorage,
};
use iroh::SecretKey;

/// ALPN for graft compute jobs.
pub const COMPUTE_ALPN: &[u8] = b"/graft/compute/1";

/// Default HLS segment duration in seconds.
pub const HLS_SEGMENT_SECS: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ComputeMsg {
    Transcode {
        video_hash: [u8; 32],
        provider_ticket: String,
    },
    Pull {
        hashes: Vec<[u8; 32]>,
        provider_ticket: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentInfo {
    pub name: String,
    pub hash: [u8; 32],
    pub size: u64,
    pub duration: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputeReply {
    pub ok: bool,
    pub manifest_hash: Option<[u8; 32]>,
    pub segments: Vec<SegmentInfo>,
    pub error: Option<String>,
}

pub use crate::manifest::{HlsManifest, ManifestSegment};

/// Human metadata attached at publish time.
#[derive(Debug, Clone, Default)]
pub struct PublishMeta {
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
}

/// Result of encrypted HLS import. The content key is not part of the result:
/// once sealed, only the escrow `shares` (one per capsule holder) remain.
#[derive(Debug, Clone)]
pub struct EncryptedHlsResult {
    pub manifest_hash: [u8; 32],
    pub segments: Vec<SegmentInfo>,
    pub total_bytes: u64,
    pub video_id: String,
    pub capsule_hash: [u8; 32],
    /// Signed capsule (also stored as a blob at `capsule_hash`).
    pub capsule: Option<KeyCapsule>,
    /// `shares[i]` belongs to `capsule.holders[i]`.
    pub shares: Vec<EscrowShare>,
    pub title: String,
    pub thumbnail_hash: Option<String>,
    pub duration_secs: f64,
}

/// Accepts compute jobs (transcode / pull) from peers.
#[derive(Debug, Clone)]
pub struct ComputeProtocol {
    storage: Arc<BlobStorage>,
    ledger: Arc<ReciprocityLedger>,
    endpoint: Endpoint,
    memory_lookup: MemoryLookup,
    work_dir: PathBuf,
    leech: bool,
}

impl ComputeProtocol {
    pub fn new(
        storage: Arc<BlobStorage>,
        ledger: Arc<ReciprocityLedger>,
        endpoint: Endpoint,
        memory_lookup: MemoryLookup,
        work_dir: PathBuf,
        leech: bool,
    ) -> Self {
        Self {
            storage,
            ledger,
            endpoint,
            memory_lookup,
            work_dir,
            leech,
        }
    }
}

impl ProtocolHandler for ComputeProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        let reply = match handle_job(self, peer.to_string(), &mut recv).await {
            Ok(r) => r,
            Err(err) => {
                warn!("compute job error for {peer}: {err:#}");
                ComputeReply {
                    ok: false,
                    manifest_hash: None,
                    segments: Vec::new(),
                    error: Some(format!("{err:#}")),
                }
            }
        };
        if let Err(err) = write_msg(&mut send, &reply).await {
            warn!("failed to send compute reply to {peer}: {err:#}");
        }
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

async fn handle_job(
    proto: &ComputeProtocol,
    peer_id: String,
    recv: &mut RecvStream,
) -> Result<ComputeReply> {
    let msg: ComputeMsg = read_msg(recv).await.context("decode compute msg")?;
    if proto.leech {
        info!("sim_event leech_refuse_compute peer={peer_id}");
        return Ok(ComputeReply {
            ok: false,
            manifest_hash: None,
            segments: Vec::new(),
            error: Some("leech".into()),
        });
    }
    match msg {
        ComputeMsg::Transcode {
            video_hash,
            provider_ticket,
        } => {
            let hash = Hash::from_bytes(video_hash);
            let provider = parse_ticket(&provider_ticket)?;
            proto.memory_lookup.add_endpoint_info(provider.clone());
            fetch_into_store(&proto.endpoint, &proto.storage, hash, provider).await?;

            let job_dir = proto.work_dir.join(format!("job-{}", hash.to_hex()));
            std::fs::create_dir_all(&job_dir)?;
            let input = job_dir.join("input.mp4");
            proto.storage.export_to_path(hash, &input).await?;

            let enc = run_ffmpeg_hls(
                &proto.storage,
                &job_dir,
                &input,
                None,
                PublishMeta::default(),
            )
            .await;
            let _ = std::fs::remove_dir_all(&job_dir);
            // Same heavy/software gate as local publish: a CPU-only peer refuses here.
            let enc = enc?;

            proto
                .ledger
                .record_compute_served(&peer_id, enc.total_bytes)?;
            info!(
                "sim_event transcode_job ok segments={} bytes={} peer={peer_id} manifest={}",
                enc.segments.len(),
                enc.total_bytes,
                Hash::from_bytes(enc.manifest_hash),
            );
            Ok(ComputeReply {
                ok: true,
                manifest_hash: Some(enc.manifest_hash),
                segments: enc.segments,
                error: None,
            })
        }
        ComputeMsg::Pull {
            hashes,
            provider_ticket,
        } => {
            let provider = parse_ticket(&provider_ticket)?;
            proto.memory_lookup.add_endpoint_info(provider.clone());
            let mut pulled = Vec::new();
            for bytes in &hashes {
                let hash = Hash::from_bytes(*bytes);
                fetch_into_store(&proto.endpoint, &proto.storage, hash, provider.clone()).await?;
                let size = proto.storage.pinned_size(hash)?.unwrap_or(0);
                pulled.push(SegmentInfo {
                    name: hash.to_hex(),
                    hash: *bytes,
                    size,
                    duration: 0.0,
                });
            }
            info!(
                "sim_event pull_job ok hashes={} peer={peer_id}",
                pulled.len()
            );
            Ok(ComputeReply {
                ok: true,
                manifest_hash: None,
                segments: pulled,
                error: None,
            })
        }
    }
}

/// Local ffmpeg HLS remux used as fallback when no remote worker is available.
pub async fn transcode_local(
    storage: &BlobStorage,
    work_dir: &Path,
    video_hash: Hash,
) -> Result<(Hash, Vec<SegmentInfo>, u64)> {
    let job_dir = work_dir.join(format!("local-{}", video_hash.to_hex()));
    std::fs::create_dir_all(&job_dir)?;
    let input = job_dir.join("input.mp4");
    storage.export_to_path(video_hash, &input).await?;
    let enc = run_ffmpeg_hls(storage, &job_dir, &input, None, PublishMeta::default()).await;
    let _ = std::fs::remove_dir_all(&job_dir);
    let enc = enc?;
    Ok((
        Hash::from_bytes(enc.manifest_hash),
        enc.segments,
        enc.total_bytes,
    ))
}

/// Local encrypted transcode used by sim / upload path.
pub async fn transcode_local_encrypted(
    storage: &BlobStorage,
    work_dir: &Path,
    video_hash: Hash,
    creator: &SecretKey,
    holders: &[[u8; 32]],
    threshold: usize,
    meta: PublishMeta,
) -> Result<EncryptedHlsResult> {
    let job_dir = work_dir.join(format!("job-{}", video_hash.to_hex()));
    let _ = std::fs::remove_dir_all(&job_dir);
    std::fs::create_dir_all(&job_dir)?;
    let input = job_dir.join("input.mp4");
    storage.export_to_path(video_hash, &input).await?;
    let enc = run_ffmpeg_hls(
        storage,
        &job_dir,
        &input,
        Some(EncryptOpts {
            creator,
            holders,
            threshold,
        }),
        meta,
    )
    .await;
    let _ = std::fs::remove_dir_all(&job_dir);
    enc
}

/// Segments + poster pulled from a remote transcode worker (still plaintext).
#[derive(Debug)]
pub struct RemoteTranscodeOutput {
    pub segments: Vec<Bytes>,
    pub thumbnail_plain: Option<Vec<u8>>,
}

/// Download a worker's plaintext HLS output without pinning it in `storage`.
///
/// Blobs are fetched into a throwaway FsStore (BLAKE3-verified) and dropped, so
/// the publisher never keeps plaintext segments once they are sealed.
pub async fn fetch_remote_transcode(
    endpoint: &Endpoint,
    worker: EndpointAddr,
    reply: &ComputeReply,
) -> Result<RemoteTranscodeOutput> {
    if !reply.ok {
        bail!(
            "transcode worker refused: {}",
            reply.error.clone().unwrap_or_else(|| "unknown".into())
        );
    }
    let manifest_hash = Hash::from_bytes(
        reply
            .manifest_hash
            .context("transcode reply missing manifest hash")?,
    );
    if reply.segments.is_empty() {
        bail!("transcode reply had no segments");
    }

    let tmp = std::env::temp_dir().join(format!(
        "graft-remote-{}-{}-{}",
        manifest_hash.to_hex(),
        std::process::id(),
        manifest::now_ms()
    ));
    std::fs::create_dir_all(&tmp).context("create temp FsStore dir")?;
    let result = fetch_remote_transcode_inner(endpoint, worker, reply, manifest_hash, &tmp).await;
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

async fn fetch_remote_transcode_inner(
    endpoint: &Endpoint,
    worker: EndpointAddr,
    reply: &ComputeReply,
    manifest_hash: Hash,
    tmp: &Path,
) -> Result<RemoteTranscodeOutput> {
    let store = FsStore::load(tmp).await.context("open temp FsStore")?;
    let fetch = |hash: Hash| {
        let store = &store;
        let worker = worker.clone();
        async move {
            let conn = endpoint
                .connect(worker, iroh_blobs::ALPN)
                .await
                .context("connect transcode worker for blob fetch")?;
            store
                .remote()
                .fetch(conn, hash)
                .await
                .map_err(|e| anyhow::anyhow!("fetch {hash} from worker: {e}"))?;
            store
                .blobs()
                .get_bytes(hash)
                .await
                .map_err(|e| anyhow::anyhow!("read {hash}: {e}"))
        }
    };

    let manifest_bytes = fetch(manifest_hash).await?;
    let worker_manifest: HlsManifest =
        serde_json::from_slice(&manifest_bytes).context("parse worker manifest")?;
    if worker_manifest.encrypted {
        bail!("transcode worker returned an encrypted manifest");
    }

    let mut segments = Vec::with_capacity(reply.segments.len());
    for seg in &reply.segments {
        segments.push(fetch(Hash::from_bytes(seg.hash)).await?);
    }
    let thumbnail_plain = match worker_manifest
        .thumbnail_hash
        .as_deref()
        .and_then(|h| h.parse::<Hash>().ok())
    {
        Some(h) => fetch(h).await.ok().map(|b| b.to_vec()),
        None => None,
    };
    Ok(RemoteTranscodeOutput {
        segments,
        thumbnail_plain,
    })
}

/// Seal a remote worker's plaintext segments locally (encrypt, capsule, manifest).
pub async fn seal_remote_transcode(
    storage: &BlobStorage,
    work_dir: &Path,
    video_hash: Hash,
    remote: RemoteTranscodeOutput,
    creator: &SecretKey,
    holders: &[[u8; 32]],
    threshold: usize,
    meta: PublishMeta,
) -> Result<EncryptedHlsResult> {
    let job_dir = work_dir.join(format!("remote-{}", video_hash.to_hex()));
    let _ = std::fs::remove_dir_all(&job_dir);
    std::fs::create_dir_all(&job_dir)?;
    let result = async {
        for (idx, seg) in remote.segments.iter().enumerate() {
            // Index-based names: never trust worker-supplied file names.
            std::fs::write(job_dir.join(format!("seg{idx:03}.ts")), seg)
                .context("write remote segment")?;
        }
        seal_hls_job_dir(
            storage,
            &job_dir,
            remote.thumbnail_plain.clone(),
            Some(EncryptOpts {
                creator,
                holders,
                threshold,
            }),
            meta,
        )
        .await
    }
    .await;
    let _ = std::fs::remove_dir_all(&job_dir);
    result
}

struct EncryptOpts<'a> {
    creator: &'a SecretKey,
    /// Escrow holders; share `i` goes to `holders[i - 1]`.
    holders: &'a [[u8; 32]],
    threshold: usize,
}

/// Jobs at or below both limits are "light": copy or a short software encode is fine.
pub const LIGHT_MAX_SECS: f64 = 120.0;
pub const LIGHT_MAX_BYTES: u64 = 80 * 1024 * 1024;

/// Hardware H.264 encoders graft can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwEncoder {
    Nvenc,
    Vaapi,
}

/// Video stream facts needed to decide whether a stream copy is TV/ARM-safe.
#[derive(Debug, Clone, Default)]
pub struct VideoStreamInfo {
    pub codec: String,
    pub profile: Option<String>,
    pub level: Option<i64>,
    pub pix_fmt: Option<String>,
}

/// What `ffprobe` told us about a job input.
#[derive(Debug, Clone, Default)]
pub struct MediaProbe {
    /// `None` when the container does not report a duration (treated as heavy).
    pub duration_secs: Option<f64>,
    pub size_bytes: u64,
    pub video: Option<VideoStreamInfo>,
    pub audio_codec: Option<String>,
}

/// How a job will be turned into H.264 + AAC HLS segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodePlan {
    /// Source is already TV-safe H.264 (+ AAC): remux only, no encode.
    CopyH264,
    /// `libx264`. Only ever chosen for light jobs.
    SoftH264,
    /// GPU H.264 encode.
    Hw(HwEncoder),
}

/// A heavy job reached a node with no usable hardware encoder.
#[derive(Debug, Clone)]
pub struct HeavyNeedsHw {
    pub duration_secs: Option<f64>,
    pub size_bytes: u64,
}

impl std::fmt::Display for HeavyNeedsHw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dur = self
            .duration_secs
            .map(|d| format!("{d:.0}s"))
            .unwrap_or_else(|| "unknown duration".into());
        write!(
            f,
            "heavy transcode requires NVENC/VAAPI (software encode refused; {dur}, {} MiB)",
            self.size_bytes / (1024 * 1024)
        )
    }
}

impl std::error::Error for HeavyNeedsHw {}

/// True when the job is above the light limits (or its duration is unknown).
pub fn is_heavy(probe: &MediaProbe) -> bool {
    probe.size_bytes > LIGHT_MAX_BYTES
        || probe
            .duration_secs
            .map(|d| d > LIGHT_MAX_SECS)
            .unwrap_or(true)
}

/// Already H.264 yuv420p, Baseline/Main/High at level <= 4.1, with AAC or no audio.
pub fn can_copy_h264(probe: &MediaProbe) -> bool {
    let Some(v) = &probe.video else {
        return false;
    };
    let profile_ok = matches!(
        v.profile.as_deref(),
        Some("Baseline" | "Constrained Baseline" | "Main" | "High")
    );
    let level_ok = v.level.is_some_and(|l| (9..=41).contains(&l));
    let pix_ok = v.pix_fmt.as_deref() == Some("yuv420p");
    let audio_ok = probe
        .audio_codec
        .as_deref()
        .map(|c| c == "aac")
        .unwrap_or(true);
    v.codec == "h264" && profile_ok && level_ok && pix_ok && audio_ok
}

/// Choose how to encode. Heavy jobs never get software.
pub fn plan_encode(
    probe: &MediaProbe,
    hw: Option<HwEncoder>,
) -> std::result::Result<EncodePlan, HeavyNeedsHw> {
    if can_copy_h264(probe) {
        return Ok(EncodePlan::CopyH264);
    }
    if let Some(hw) = hw {
        return Ok(EncodePlan::Hw(hw));
    }
    if is_heavy(probe) {
        return Err(HeavyNeedsHw {
            duration_secs: probe.duration_secs,
            size_bytes: probe.size_bytes,
        });
    }
    Ok(EncodePlan::SoftH264)
}

/// Run `ffprobe` on a local file.
pub async fn probe_media(path: &Path) -> Result<MediaProbe> {
    let size_bytes = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    let out = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,codec_name,profile,level,pix_fmt",
            "-of",
            "json",
            path.to_str().context("path utf8")?,
        ])
        .kill_on_drop(true)
        .output()
        .await
        .context("spawn ffprobe")?;
    if !out.status.success() {
        bail!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_probe_json(&out.stdout, size_bytes)
}

fn parse_probe_json(raw: &[u8], size_bytes: u64) -> Result<MediaProbe> {
    let v: serde_json::Value = serde_json::from_slice(raw).context("parse ffprobe json")?;
    let duration_secs = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0);
    let mut probe = MediaProbe {
        duration_secs,
        size_bytes,
        video: None,
        audio_codec: None,
    };
    if let Some(streams) = v["streams"].as_array() {
        for s in streams {
            let name = s["codec_name"].as_str().unwrap_or_default().to_string();
            match s["codec_type"].as_str() {
                Some("video") if probe.video.is_none() => {
                    probe.video = Some(VideoStreamInfo {
                        codec: name,
                        profile: s["profile"].as_str().map(str::to_string),
                        level: s["level"].as_i64(),
                        pix_fmt: s["pix_fmt"].as_str().map(str::to_string),
                    });
                }
                Some("audio") if probe.audio_codec.is_none() => {
                    probe.audio_codec = Some(name);
                }
                _ => {}
            }
        }
    }
    Ok(probe)
}

static HW_ENCODER: tokio::sync::OnceCell<Option<HwEncoder>> = tokio::sync::OnceCell::const_new();

/// First usable GPU H.264 encoder on this host (`h264_nvenc`, then `h264_vaapi`).
///
/// Verified by encoding one real frame, not by trusting `ffmpeg -encoders`
/// (distro ffmpeg lists NVENC even when no NVIDIA driver is present).
pub async fn detect_video_encoder() -> Option<HwEncoder> {
    *HW_ENCODER.get_or_init(probe_hw_encoder).await
}

fn vaapi_device() -> Option<String> {
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes.first().map(|p| p.display().to_string())
}

async fn probe_hw_encoder() -> Option<HwEncoder> {
    // Operator override: `GRAFT_HW_ENCODER=none|nvenc|vaapi|auto` (default auto).
    // `none` makes this node refuse/offload heavy jobs even if it has a GPU.
    let want = std::env::var("GRAFT_HW_ENCODER")
        .unwrap_or_default()
        .to_lowercase();
    if want == "none" {
        info!("GRAFT_HW_ENCODER=none: hardware encoding disabled");
        return None;
    }
    let allow_nvenc = want.is_empty() || want == "auto" || want == "nvenc";
    let allow_vaapi = want.is_empty() || want == "auto" || want == "vaapi";
    let listed = tokio::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let listed = String::from_utf8_lossy(&listed.stdout);
    if allow_nvenc && listed.contains("h264_nvenc") && try_hw_encode(HwEncoder::Nvenc, None).await {
        info!("hardware encoder: h264_nvenc");
        return Some(HwEncoder::Nvenc);
    }
    if allow_vaapi
        && listed.contains("h264_vaapi")
        && let Some(dev) = vaapi_device()
        && try_hw_encode(HwEncoder::Vaapi, Some(&dev)).await
    {
        info!("hardware encoder: h264_vaapi ({dev})");
        return Some(HwEncoder::Vaapi);
    }
    info!("no usable hardware H.264 encoder (heavy transcodes need a GPU peer)");
    None
}

async fn try_hw_encode(enc: HwEncoder, vaapi_dev: Option<&str>) -> bool {
    let mut args: Vec<String> = vec!["-hide_banner".into(), "-v".into(), "error".into()];
    if let (HwEncoder::Vaapi, Some(dev)) = (enc, vaapi_dev) {
        args.extend(["-vaapi_device".into(), dev.into()]);
    }
    args.extend([
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "color=c=black:s=640x360:d=0.2".into(),
    ]);
    match enc {
        HwEncoder::Nvenc => args.extend(["-c:v".into(), "h264_nvenc".into()]),
        HwEncoder::Vaapi => args.extend([
            "-vf".into(),
            "format=nv12,hwupload".into(),
            "-c:v".into(),
            "h264_vaapi".into(),
        ]),
    }
    args.extend([
        "-frames:v".into(),
        "1".into(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ]);
    let run = tokio::process::Command::new("ffmpeg")
        .args(&args)
        .kill_on_drop(true)
        .output();
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(20), run).await,
        Ok(Ok(out)) if out.status.success()
    )
}

/// `ffmpeg` argv for one H.264 + AAC HLS job. Output is TV/ARM-friendly:
/// yuv420p, High profile, level 4.1, 1080p cap, AAC stereo.
pub fn ffmpeg_hls_args(
    plan: EncodePlan,
    input: &str,
    seg_pattern: &str,
    playlist: &str,
    vaapi_dev: Option<&str>,
) -> Vec<String> {
    let s = |x: &str| x.to_string();
    let mut a: Vec<String> = vec![s("-y")];
    if let (EncodePlan::Hw(HwEncoder::Vaapi), Some(dev)) = (plan, vaapi_dev) {
        a.extend([s("-vaapi_device"), s(dev)]);
    }
    a.extend([s("-i"), s(input)]);

    let scale = "scale=-2:'min(1080,ih)'";
    let force_kf = format!("expr:gte(t,n_forced*{HLS_SEGMENT_SECS})");
    let aac = [
        s("-c:a"),
        s("aac"),
        s("-b:a"),
        s("128k"),
        s("-ac"),
        s("2"),
        s("-ar"),
        s("44100"),
    ];
    match plan {
        EncodePlan::CopyH264 => {
            a.extend([s("-c:v"), s("copy"), s("-c:a"), s("copy")]);
        }
        EncodePlan::SoftH264 => {
            a.extend([
                s("-vf"),
                s(scale),
                s("-c:v"),
                s("libx264"),
                s("-preset"),
                s("veryfast"),
                s("-pix_fmt"),
                s("yuv420p"),
                s("-profile:v"),
                s("high"),
                s("-level"),
                s("4.1"),
            ]);
            a.extend(aac);
            // Split on HLS boundaries even when source GOPs are long.
            a.extend([s("-force_key_frames"), force_kf]);
        }
        EncodePlan::Hw(HwEncoder::Nvenc) => {
            a.extend([
                s("-vf"),
                s(scale),
                s("-c:v"),
                s("h264_nvenc"),
                s("-preset"),
                s("p4"),
                s("-rc"),
                s("vbr"),
                s("-cq"),
                s("23"),
                s("-b:v"),
                s("0"),
                s("-maxrate"),
                s("20M"),
                s("-bufsize"),
                s("40M"),
                s("-pix_fmt"),
                s("yuv420p"),
                s("-profile:v"),
                s("high"),
                s("-level"),
                s("4.1"),
                s("-forced-idr"),
                s("1"),
            ]);
            a.extend(aac);
            a.extend([s("-force_key_frames"), force_kf]);
        }
        EncodePlan::Hw(HwEncoder::Vaapi) => {
            a.extend([
                s("-vf"),
                format!("{scale},format=nv12,hwupload"),
                s("-c:v"),
                s("h264_vaapi"),
                s("-qp"),
                s("23"),
                s("-profile:v"),
                s("high"),
                s("-level"),
                s("41"),
            ]);
            a.extend(aac);
            a.extend([s("-force_key_frames"), force_kf]);
        }
    }
    a.extend([
        s("-f"),
        s("hls"),
        s("-hls_time"),
        HLS_SEGMENT_SECS.to_string(),
        s("-hls_list_size"),
        s("0"),
        s("-hls_flags"),
        s("independent_segments"),
        s("-hls_segment_filename"),
        s(seg_pattern),
        s(playlist),
    ]);
    a
}

async fn run_ffmpeg_once(
    plan: EncodePlan,
    input: &Path,
    seg_pattern: &Path,
    playlist: &Path,
) -> Result<()> {
    let vaapi_dev = vaapi_device();
    let args = ffmpeg_hls_args(
        plan,
        input.to_str().context("input path utf8")?,
        seg_pattern.to_str().context("seg pattern utf8")?,
        playlist.to_str().context("playlist utf8")?,
        vaapi_dev.as_deref(),
    );
    let out = tokio::process::Command::new("ffmpeg")
        .args(&args)
        .kill_on_drop(true)
        .output()
        .await
        .context("spawn ffmpeg")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("ffmpeg ({plan:?}) failed: {stderr}");
    }
    Ok(())
}

fn clear_hls_outputs(job_dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(job_dir) {
        for e in rd.flatten() {
            let p = e.path();
            let is_out = p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("ts") || x.eq_ignore_ascii_case("m3u8"));
            if is_out {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

async fn run_ffmpeg_hls(
    storage: &BlobStorage,
    job_dir: &Path,
    input: &Path,
    encrypt: Option<EncryptOpts<'_>>,
    meta: PublishMeta,
) -> Result<EncryptedHlsResult> {
    let playlist = job_dir.join("index.m3u8");
    let seg_pattern = job_dir.join("seg%03d.ts");

    let probe = probe_media(input).await?;
    let hw = detect_video_encoder().await;
    let plan = plan_encode(&probe, hw).map_err(anyhow::Error::new)?;
    let heavy = is_heavy(&probe);
    info!(
        "transcode plan={plan:?} heavy={heavy} duration={:?} bytes={}",
        probe.duration_secs, probe.size_bytes
    );

    if let Err(err) = run_ffmpeg_once(plan, input, &seg_pattern, &playlist).await {
        // Heavy jobs never fall back to software. Light jobs may, so a flaky
        // GPU session or an odd source does not break short demos.
        if heavy || plan == EncodePlan::SoftH264 {
            return Err(err);
        }
        warn!("{plan:?} failed on light job, retrying software H.264: {err:#}");
        clear_hls_outputs(job_dir);
        run_ffmpeg_once(EncodePlan::SoftH264, input, &seg_pattern, &playlist).await?;
    }

    let thumbnail_plain = extract_thumbnail(input, job_dir).await;
    seal_hls_job_dir(storage, job_dir, thumbnail_plain, encrypt, meta).await
}

/// First-frame poster (plaintext JPEG), if ffmpeg can produce one.
async fn extract_thumbnail(input: &Path, job_dir: &Path) -> Option<Vec<u8>> {
    let thumb_path = job_dir.join("thumb.jpg");
    let out = tokio::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-i",
            input.to_str()?,
            "-ss",
            "0",
            "-vframes",
            "1",
            "-q:v",
            "5",
            thumb_path.to_str()?,
        ])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    std::fs::read(&thumb_path).ok()
}

/// Import the `.ts` segments in `job_dir` into `storage` (encrypting when asked),
/// write the capsule + manifest, and return the publish result.
async fn seal_hls_job_dir(
    storage: &BlobStorage,
    job_dir: &Path,
    thumbnail_plain: Option<Vec<u8>>,
    encrypt: Option<EncryptOpts<'_>>,
    meta: PublishMeta,
) -> Result<EncryptedHlsResult> {
    let mut segments = Vec::new();
    let mut total_bytes = 0u64;
    let mut entries: Vec<_> = std::fs::read_dir(job_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|x| x.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("ts"))
        })
        .collect();
    entries.sort();

    // The content key only ever exists as a Feldman-dealt secret; it lives in
    // this function's stack frame until the shares are produced and then drops.
    let dealing = match &encrypt {
        Some(opts) => {
            if opts.holders.is_empty() {
                bail!("encrypted publish needs at least one escrow holder");
            }
            let t = opts.threshold.clamp(1, opts.holders.len());
            Some(escrow::deal(opts.holders.len(), t)?)
        }
        None => None,
    };
    let video_key: [u8; 32] = match &dealing {
        Some(d) => d.content_key,
        None => rand::random(),
    };
    let nonce_seed = random_nonce_seed();
    let video_id = match (&dealing, &encrypt) {
        (Some(d), Some(o)) => {
            manifest::video_id_for_escrow(o.creator.public().as_bytes(), &d.commitments)
        }
        _ => manifest::video_id_from_key(&video_key),
    };
    let mut segment_nonces = Vec::new();
    let do_encrypt = encrypt.is_some();

    for (idx, path) in entries.into_iter().enumerate() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("seg.ts")
            .to_string();
        let seg_dur = probe_duration_secs(&path)
            .await
            .unwrap_or(HLS_SEGMENT_SECS as f64);
        let (hash, size) = if do_encrypt {
            let plain = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            let nonce = segment_nonce(&nonce_seed, idx as u32);
            segment_nonces.push(nonce);
            let cipher = encrypt_segment(&video_key, &nonce, &plain)?;
            let size = cipher.len() as u64;
            let hash = storage.import_bytes(&cipher).await?;
            (hash, size)
        } else {
            let meta = std::fs::metadata(&path)?;
            let size = meta.len();
            let hash = storage.import_path(&path).await?;
            (hash, size)
        };
        total_bytes = total_bytes.saturating_add(size);
        segments.push(SegmentInfo {
            name,
            hash: *hash.as_bytes(),
            size,
            duration: seg_dur,
        });
    }
    if segments.is_empty() {
        bail!("ffmpeg produced no .ts segments");
    }

    let creator_pubkey = encrypt
        .as_ref()
        .map(|o| {
            o.creator
                .public()
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        })
        .unwrap_or_default();

    let (shares, capsule_hash, capsule_hex, capsule_out) =
        if let (Some(opts), Some(dealing)) = (&encrypt, dealing) {
            let capsule = sign_capsule(
                opts.creator,
                KeyCapsule {
                    video_id: video_id.clone(),
                    creator_pubkey: *opts.creator.public().as_bytes(),
                    seq: 0,
                    cipher: CIPHER_XCHACHA.into(),
                    nonce_seed,
                    segment_nonces: segment_nonces.clone(),
                    escrow_commitments: dealing.commitments.clone(),
                    holders: opts.holders.to_vec(),
                    creator_sig: Vec::new(),
                },
            );
            let capsule_bytes = serde_json::to_vec(&capsule).context("serialize capsule")?;
            total_bytes = total_bytes.saturating_add(capsule_bytes.len() as u64);
            let capsule_hash = storage.import_bytes(&capsule_bytes).await?;
            (
                dealing.shares,
                *capsule_hash.as_bytes(),
                Some(capsule_hash.to_hex()),
                Some(capsule),
            )
        } else {
            (Vec::new(), [0u8; 32], None, None)
        };

    // Optional poster frame (first frame), encrypted like a segment when encrypting.
    let mut thumbnail_hash = None;
    if let Some(plain) = thumbnail_plain {
        let (hash, size) = if do_encrypt {
            let nonce = segment_nonce(&nonce_seed, segments.len() as u32);
            let cipher = encrypt_segment(&video_key, &nonce, &plain)?;
            let size = cipher.len() as u64;
            let hash = storage.import_bytes(&cipher).await?;
            (hash, size)
        } else {
            let size = plain.len() as u64;
            let hash = storage.import_bytes(&plain).await?;
            (hash, size)
        };
        total_bytes = total_bytes.saturating_add(size);
        thumbnail_hash = Some(hash.to_hex());
    }

    let duration_secs: f64 = segments.iter().map(|s| s.duration).sum();
    let max_seg = segments
        .iter()
        .map(|s| s.duration)
        .fold(HLS_SEGMENT_SECS as f64, f64::max);
    let title = if meta.title.trim().is_empty() {
        format!("Video {}", &video_id[..video_id.len().min(8)])
    } else {
        meta.title.trim().to_string()
    };

    let manifest = HlsManifest {
        version: 1,
        segment_duration: max_seg,
        segments: segments
            .iter()
            .map(|s| ManifestSegment {
                name: s.name.clone(),
                hash: Hash::from_bytes(s.hash).to_hex(),
                size: s.size,
                duration: Some(s.duration),
            })
            .collect(),
        video_id: video_id.clone(),
        key_capsule_hash: capsule_hex,
        encrypted: do_encrypt,
        kind: ContentKind::VideoHls,
        title: title.clone(),
        description: meta.description,
        tags: meta.tags,
        thumbnail_hash: thumbnail_hash.clone(),
        duration_secs: Some(duration_secs),
        created_at_ms: manifest::now_ms(),
        creator_pubkey,
    };
    let manifest_bytes = serde_json::to_vec(&manifest).context("serialize manifest")?;
    total_bytes = total_bytes.saturating_add(manifest_bytes.len() as u64);
    let manifest_hash = storage.import_bytes(&manifest_bytes).await?;
    Ok(EncryptedHlsResult {
        manifest_hash: *manifest_hash.as_bytes(),
        segments,
        total_bytes,
        video_id,
        capsule_hash,
        capsule: capsule_out,
        shares,
        title,
        thumbnail_hash,
        duration_secs,
    })
}

pub async fn fetch_into_store(
    endpoint: &Endpoint,
    storage: &BlobStorage,
    hash: Hash,
    provider: EndpointAddr,
) -> Result<u64> {
    if storage.contains(hash).await? {
        return Ok(storage.pinned_size(hash)?.unwrap_or(0));
    }
    let conn = endpoint
        .connect(provider, iroh_blobs::ALPN)
        .await
        .context("connect provider for compute fetch")?;
    storage
        .store()
        .remote()
        .fetch(conn, hash)
        .await
        .map_err(|e| anyhow::anyhow!("fetch blob {hash}: {e}"))?;
    let bytes = storage.get_bytes(hash).await?;
    let size = bytes.len() as u64;
    storage.pin(hash, size)?;
    Ok(size)
}

/// Dial a peer and run a compute RPC.
pub async fn rpc(endpoint: &Endpoint, peer: EndpointAddr, msg: ComputeMsg) -> Result<ComputeReply> {
    let conn = endpoint
        .connect(peer, COMPUTE_ALPN)
        .await
        .context("connect compute ALPN")?;
    let (mut send, mut recv) = conn.open_bi().await.context("open compute bi")?;
    write_msg(&mut send, &msg).await?;
    send.finish()?;
    let reply: ComputeReply = read_msg(&mut recv).await.context("decode compute reply")?;
    Ok(reply)
}

pub fn parse_ticket(s: &str) -> Result<EndpointAddr> {
    let ticket: EndpointTicket = s.parse().context("parse provider ticket")?;
    Ok(ticket.endpoint_addr().clone())
}

async fn write_msg<T: Serialize>(send: &mut SendStream, msg: &T) -> Result<()> {
    let bytes = postcard::to_allocvec(msg).context("postcard encode")?;
    let len = u32::try_from(bytes.len()).context("message too large")?;
    send.write_all(&len.to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

async fn read_msg<T: for<'de> Deserialize<'de>>(recv: &mut RecvStream) -> Result<T> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 16 * 1024 * 1024 {
        bail!("compute message too large: {len}");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    postcard::from_bytes(&buf).context("postcard decode")
}

async fn probe_duration_secs(path: &Path) -> Result<f64> {
    let out = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            path.to_str().context("path utf8")?,
        ])
        .output()
        .await
        .context("spawn ffprobe")?;
    if !out.status.success() {
        bail!("ffprobe failed");
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.trim()
        .parse::<f64>()
        .with_context(|| format!("parse duration {:?}", s.trim()))
}

/// Build an HLS playlist that points segments at `/blob/{hash}`.
pub fn build_playlist_m3u8(manifest: &HlsManifest) -> String {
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
        out.push_str(&format!("#EXTINF:{dur:.3},\n/blob/{}\n", seg.hash));
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h264_probe(duration: f64, size: u64) -> MediaProbe {
        MediaProbe {
            duration_secs: Some(duration),
            size_bytes: size,
            video: Some(VideoStreamInfo {
                codec: "h264".into(),
                profile: Some("High".into()),
                level: Some(41),
                pix_fmt: Some("yuv420p".into()),
            }),
            audio_codec: Some("aac".into()),
        }
    }

    fn mpeg4_probe(duration: f64, size: u64) -> MediaProbe {
        MediaProbe {
            duration_secs: Some(duration),
            size_bytes: size,
            video: Some(VideoStreamInfo {
                codec: "mpeg4".into(),
                profile: None,
                level: None,
                pix_fmt: Some("yuv420p".into()),
            }),
            audio_codec: None,
        }
    }

    #[test]
    fn heavy_without_hw_is_refused() {
        let long = mpeg4_probe(LIGHT_MAX_SECS + 1.0, 1024);
        assert!(is_heavy(&long));
        let err = plan_encode(&long, None).unwrap_err();
        assert!(err.to_string().contains("software encode refused"));

        let big = mpeg4_probe(10.0, LIGHT_MAX_BYTES + 1);
        assert!(plan_encode(&big, None).is_err());

        let unknown = MediaProbe {
            duration_secs: None,
            ..mpeg4_probe(0.0, 1024)
        };
        assert!(plan_encode(&unknown, None).is_err());
    }

    #[test]
    fn light_without_hw_may_use_software() {
        let p = mpeg4_probe(30.0, 1024);
        assert!(!is_heavy(&p));
        assert_eq!(plan_encode(&p, None).unwrap(), EncodePlan::SoftH264);
    }

    #[test]
    fn hw_is_used_for_heavy_and_light_non_copyable() {
        let heavy = mpeg4_probe(3600.0, 1 << 30);
        assert_eq!(
            plan_encode(&heavy, Some(HwEncoder::Nvenc)).unwrap(),
            EncodePlan::Hw(HwEncoder::Nvenc)
        );
        let light = mpeg4_probe(10.0, 1024);
        assert_eq!(
            plan_encode(&light, Some(HwEncoder::Vaapi)).unwrap(),
            EncodePlan::Hw(HwEncoder::Vaapi)
        );
    }

    #[test]
    fn tv_safe_h264_is_copied_never_encoded() {
        assert_eq!(
            plan_encode(&h264_probe(10.0, 1024), None).unwrap(),
            EncodePlan::CopyH264
        );
        // Copy is a remux, so it is fine even for a heavy file on a CPU-only host.
        assert_eq!(
            plan_encode(&h264_probe(7200.0, 4 << 30), None).unwrap(),
            EncodePlan::CopyH264
        );
        let mut hi10 = h264_probe(10.0, 1024);
        hi10.video.as_mut().unwrap().profile = Some("High 10".into());
        assert!(!can_copy_h264(&hi10));
        let mut lvl52 = h264_probe(10.0, 1024);
        lvl52.video.as_mut().unwrap().level = Some(52);
        assert!(!can_copy_h264(&lvl52));
        let mut mp3 = h264_probe(10.0, 1024);
        mp3.audio_codec = Some("mp3".into());
        assert!(!can_copy_h264(&mp3));
        let mut no_audio = h264_probe(10.0, 1024);
        no_audio.audio_codec = None;
        assert!(can_copy_h264(&no_audio));
    }

    #[test]
    fn ffmpeg_args_match_plan() {
        let args = |plan| {
            ffmpeg_hls_args(
                plan,
                "in.mp4",
                "seg%03d.ts",
                "index.m3u8",
                Some("/dev/dri/renderD128"),
            )
        };
        let has = |a: &[String], x: &str| a.iter().any(|v| v == x);

        let nv = args(EncodePlan::Hw(HwEncoder::Nvenc));
        assert!(has(&nv, "h264_nvenc") && !has(&nv, "libx264"));
        assert!(has(&nv, "high") && has(&nv, "4.1") && has(&nv, "aac"));

        let va = args(EncodePlan::Hw(HwEncoder::Vaapi));
        assert!(has(&va, "h264_vaapi") && !has(&va, "libx264"));
        assert!(has(&va, "-vaapi_device") && has(&va, "41"));

        let cp = args(EncodePlan::CopyH264);
        assert!(!has(&cp, "libx264") && !has(&cp, "h264_nvenc"));
        assert!(has(&cp, "copy") && !has(&cp, "-force_key_frames"));

        let sw = args(EncodePlan::SoftH264);
        assert!(has(&sw, "libx264") && has(&sw, "high") && !has(&sw, "baseline"));
    }

    #[test]
    fn probe_json_parses() {
        let json = br#"{"streams":[{"codec_name":"h264","codec_type":"video","profile":"High","level":41,"pix_fmt":"yuv420p"},{"codec_name":"aac","codec_type":"audio"}],"format":{"duration":"12.5"}}"#;
        let p = parse_probe_json(json, 99).unwrap();
        assert_eq!(p.duration_secs, Some(12.5));
        assert_eq!(p.size_bytes, 99);
        assert!(can_copy_h264(&p));
    }

    async fn ffmpeg_ok(args: &[&str]) -> bool {
        tokio::process::Command::new("ffmpeg")
            .args(["-y", "-hide_banner", "-v", "error"])
            .args(args)
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Real ffmpeg: light clip publishes; heavy clip is refused without HW
    /// (or encoded on HW when this host has it). Never runs libx264 for heavy.
    #[tokio::test]
    async fn local_transcode_light_ok_heavy_gated() {
        let dir = std::env::temp_dir().join(format!("graft-hw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let light = dir.join("light.mp4");
        let heavy = dir.join("heavy.mp4");
        assert!(
            ffmpeg_ok(&[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x120:r=5:d=4",
                "-c:v",
                "mpeg4",
                light.to_str().unwrap()
            ])
            .await,
            "ffmpeg needed for this test"
        );
        assert!(
            ffmpeg_ok(&[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x120:r=5:d=130",
                "-c:v",
                "mpeg4",
                heavy.to_str().unwrap()
            ])
            .await
        );

        let storage = BlobStorage::open(&dir.join("store"), 512).await.unwrap();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let key = SecretKey::generate();

        let light_hash = storage
            .import_bytes(&std::fs::read(&light).unwrap())
            .await
            .unwrap();
        let enc = transcode_local_encrypted(
            &storage,
            &work,
            light_hash,
            &key,
            &[[1u8; 32], [2u8; 32], [3u8; 32]],
            2,
            PublishMeta::default(),
        )
        .await
        .expect("light publish");
        assert!(!enc.segments.is_empty());

        let heavy_hash = storage
            .import_bytes(&std::fs::read(&heavy).unwrap())
            .await
            .unwrap();
        let res = transcode_local_encrypted(
            &storage,
            &work,
            heavy_hash,
            &key,
            &[[1u8; 32], [2u8; 32], [3u8; 32]],
            2,
            PublishMeta::default(),
        )
        .await;
        match detect_video_encoder().await {
            None => {
                let err = res.expect_err("heavy must be refused without HW");
                assert!(err.downcast_ref::<HeavyNeedsHw>().is_some(), "{err:#}");
            }
            Some(_) => {
                res.expect("heavy encodes on local HW");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
