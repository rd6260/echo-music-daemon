//! MPRIS (D-Bus media player interface), so desktop media keys, widgets and
//! `playerctl` control the daemon.

use std::sync::Arc;

use mpris_server::{LoopStatus, Metadata, PlaybackStatus, Player, Time, TrackId};
use tokio::runtime::Handle;

type BoxFuture = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>;

use crate::library::covers::{CoverSize, CoverStore};
use crate::player::{Modes, PlayState, PlayerHandle, PlayerStatus};

pub fn start(player: PlayerHandle, covers: Arc<CoverStore>, name: String) {
    let main = Handle::current();
    std::thread::Builder::new()
        .name("mpris".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => return tracing::error!("mpris runtime: {e}"),
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                if let Err(e) = run(player, covers, name, main).await {
                    tracing::warn!("MPRIS disabled: {e:#}");
                }
            });
        })
        .expect("spawn mpris thread");
}

fn track_id(qid: Option<u64>) -> TrackId {
    match qid {
        Some(q) => TrackId::try_from(format!("/org/echo/track/{q}")).unwrap_or(TrackId::NO_TRACK),
        None => TrackId::NO_TRACK,
    }
}

async fn run(player: PlayerHandle, covers: Arc<CoverStore>, name: String, main: Handle) -> anyhow::Result<()> {
    let mpris = Player::builder("echo_music_daemon")
        .identity(name)
        .desktop_entry("echo-music-daemon")
        .can_play(true)
        .can_pause(true)
        .can_go_next(true)
        .can_go_previous(true)
        .can_seek(true)
        .can_control(true)
        .can_quit(false)
        .can_raise(false)
        .build()
        .await?;

    // Each MPRIS call runs the matching player command on the main runtime.
    let cb = |f: fn(PlayerHandle) -> BoxFuture| {
        let (p, m) = (player.clone(), main.clone());
        move |_: &Player| {
            let fut = f(p.clone());
            m.spawn(async move {
                if let Err(e) = fut.await {
                    tracing::debug!("mpris command: {e}");
                }
            });
        }
    };
    mpris.connect_play_pause(cb(|p| Box::pin(async move { p.toggle().await })));
    mpris.connect_play(cb(|p| Box::pin(async move { p.play(None).await })));
    mpris.connect_pause(cb(|p| Box::pin(async move { p.pause().await })));
    mpris.connect_stop(cb(|p| Box::pin(async move { p.stop().await })));
    mpris.connect_next(cb(|p| Box::pin(async move { p.next().await })));
    mpris.connect_previous(cb(|p| Box::pin(async move { p.previous().await })));

    let run = |m: &Handle, fut: BoxFuture| {
        m.spawn(async move {
            if let Err(e) = fut.await {
                tracing::debug!("mpris command: {e}");
            }
        });
    };
    {
        let (p, m) = (player.clone(), main.clone());
        mpris.connect_seek(move |_, offset| {
            let p = p.clone();
            run(&m, Box::pin(async move {
                let pos = p.status().position_ms as i64 + offset.as_millis();
                p.seek(pos.max(0) as u64).await
            }));
        });
    }
    {
        let (p, m) = (player.clone(), main.clone());
        mpris.connect_set_position(move |_, _id, time| {
            let p = p.clone();
            run(&m, Box::pin(async move { p.seek(time.as_millis().max(0) as u64).await }));
        });
    }
    {
        let (p, m) = (player.clone(), main.clone());
        mpris.connect_set_volume(move |_, v| {
            let p = p.clone();
            let v = (v * 100.0).round().clamp(0.0, 100.0) as u8;
            run(&m, Box::pin(async move { p.set_volume(v).await }));
        });
    }
    {
        let (p, m) = (player.clone(), main.clone());
        mpris.connect_set_shuffle(move |_, s| {
            let p = p.clone();
            run(&m, Box::pin(async move { p.set_modes(Modes { random: Some(s), ..Default::default() }).await }));
        });
    }
    {
        let (p, m) = (player.clone(), main.clone());
        mpris.connect_set_loop_status(move |_, l| {
            let p = p.clone();
            let modes = Modes {
                repeat: Some(l != LoopStatus::None),
                single: Some(l == LoopStatus::Track),
                ..Default::default()
            };
            run(&m, Box::pin(async move { p.set_modes(modes).await }));
        });
    }

    tokio::task::spawn_local(mpris.run());

    let mut rx = player.subscribe();
    let mut last: Option<PlayerStatus> = None;
    loop {
        let st = rx.borrow_and_update().clone();
        mpris.set_position(Time::from_millis(st.position_ms as i64));

        let prev = last.as_ref();
        if prev.map(|p| p.qid != st.qid || p.track.as_ref().map(|t| t.updated_at) != st.track.as_ref().map(|t| t.updated_at)).unwrap_or(true) {
            let mut md = Metadata::builder().trackid(track_id(st.qid));
            if let Some(t) = &st.track {
                md = md
                    .title(t.title.clone())
                    .artist([t.artist.clone()])
                    .album(t.album.clone())
                    .album_artist([t.album_artist.clone()])
                    .length(Time::from_millis(t.duration_ms));
                if let Some(n) = t.track_no {
                    md = md.track_number(n as i32);
                }
                if let Some(path) = t.cover_id.as_deref().and_then(|c| covers.path(c, CoverSize::Medium)) {
                    md = md.art_url(format!("file://{}", path.display()));
                }
            }
            let _ = mpris.set_metadata(md.build()).await;
        }
        if prev.map(|p| p.state != st.state).unwrap_or(true) {
            let s = match st.state {
                PlayState::Play => PlaybackStatus::Playing,
                PlayState::Pause => PlaybackStatus::Paused,
                PlayState::Stop => PlaybackStatus::Stopped,
            };
            let _ = mpris.set_playback_status(s).await;
        }
        if prev.map(|p| p.volume != st.volume).unwrap_or(true) {
            let _ = mpris.set_volume(f64::from(st.volume) / 100.0).await;
        }
        if prev.map(|p| p.random != st.random).unwrap_or(true) {
            let _ = mpris.set_shuffle(st.random).await;
        }
        if prev.map(|p| (p.repeat, p.single) != (st.repeat, st.single)).unwrap_or(true) {
            let l = match (st.repeat, st.single) {
                (true, true) => LoopStatus::Track,
                (true, false) => LoopStatus::Playlist,
                _ => LoopStatus::None,
            };
            let _ = mpris.set_loop_status(l).await;
        }
        if prev.map(|p| p.seek_count != st.seek_count).unwrap_or(false) {
            let _ = mpris.seeked(Time::from_millis(st.position_ms as i64)).await;
        }
        last = Some(st);
        if rx.changed().await.is_err() {
            break;
        }
    }
    Ok(())
}
