//! Audio playback: a thin wrapper around rodio 0.23's device sink and player.

use anyhow::{anyhow, Context, Result};
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

pub struct AudioEngine {
    stream: Option<MixerDeviceSink>,
    player: Option<Arc<Player>>,
    volume: f32,
    last: Option<(std::path::PathBuf, f64)>,
    /// True when the current track is a network stream, which cannot be
    /// replayed from disk and has to be re-opened instead.
    streaming: bool,
    stream_error: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    pub duration: f64,
}

impl AudioEngine {
    pub fn new(volume: f32) -> Self {
        Self {
            stream: None,
            player: None,
            volume,
            last: None,
            streaming: false,
            stream_error: None,
            duration: 0.0,
        }
    }

    pub fn ensure_stream(&mut self) -> Result<()> {
        if self.stream.is_none() {
            let stream = DeviceSinkBuilder::open_default_sink()
                .context("no audio output device (is PipeWire or ALSA running?)")?;
            self.stream = Some(stream);
        }
        Ok(())
    }

    /// Replace the current track with the file at `path`.
    pub fn load(&mut self, path: &Path, duration: f64) -> Result<()> {
        self.load_at(path, duration, true)
    }

    /// Load `path` and either play or stay paused. Resume seeks are dispatched
    /// separately on a worker thread so a slow HTTP seek never blocks the UI.
    pub fn load_at(&mut self, path: &Path, duration: f64, play: bool) -> Result<()> {
        self.ensure_stream()?;
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let source = Decoder::try_from(file).context("decode audio (expected AAC/M4A)")?;
        // The container knows its own length; this keeps a cached song's
        // duration correct even when the downloader did not report one.
        let decoded = source
            .total_duration()
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        // A seek worker may still hold the previous player's Arc, so replacing
        // `self.player` alone would leave track A audible alongside B. Stop it
        // only now that the replacement source is ready; if preparation above
        // failed, the old player keeps running.
        if let Some(old) = &self.player {
            old.stop();
        }
        let stream = self.stream.as_ref().expect("stream just ensured");
        let player = Arc::new(Player::connect_new(stream.mixer()));
        player.set_volume(self.volume);
        if !play {
            // Pause before appending so nothing from offset zero is rendered
            // while an initial resume seek runs off the UI thread.
            player.pause();
        }
        player.append(source);
        self.player = Some(player);
        self.duration = duration.max(decoded).max(0.0);
        self.last = Some((path.to_path_buf(), self.duration));
        self.streaming = false;
        self.stream_error = None;
        Ok(())
    }

    /// Start playback from an already-built source: a decoded file, or a
    /// network stream that keeps buffering while the song plays. Resume seeks
    /// are dispatched separately on a worker thread.
    pub fn load_source<S>(
        &mut self,
        source: S,
        duration: f64,
        play: bool,
        stream_error: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    ) -> Result<()>
    where
        S: Source<Item = f32> + Send + 'static,
    {
        self.ensure_stream()?;
        let decoded = source
            .total_duration()
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        // See `load_at`: stop the previous player once the replacement is
        // ready so a worker still holding it cannot leave both tracks playing.
        if let Some(old) = &self.player {
            old.stop();
        }
        let sink = self.stream.as_ref().expect("stream just ensured");
        let player = Arc::new(Player::connect_new(sink.mixer()));
        player.set_volume(self.volume);
        if !play {
            player.pause();
        }
        player.append(source);
        self.player = Some(player);
        self.duration = duration.max(decoded).max(0.0);
        self.last = None;
        self.streaming = true;
        self.stream_error = stream_error;
        Ok(())
    }

    /// True when the current track was streamed, so `replay` cannot reuse it.
    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    pub fn play(&mut self) {
        if let Some(p) = &self.player {
            p.play();
        }
    }

    pub fn pause(&mut self) {
        if let Some(p) = &self.player {
            p.pause();
        }
    }

    /// Start the current file again from the beginning (repeat-one).
    pub fn replay(&mut self) -> Result<()> {
        match self.last.clone() {
            Some((path, duration)) => self.load(&path, duration),
            None => Ok(()),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.player.as_ref().map(|p| p.is_paused()).unwrap_or(true)
    }

    pub fn is_loaded(&self) -> bool {
        self.player.is_some()
    }

    /// True when a seek can actually move playback: rodio no-ops `try_seek`
    /// on a player whose source has already ended. A paused player with a
    /// source is still seekable, so this checks the queue, not the play state.
    pub fn has_source(&self) -> bool {
        self.player.as_ref().map(|p| p.len() > 0).unwrap_or(false)
    }

    pub fn position(&self) -> f64 {
        self.player
            .as_ref()
            .map(|p| p.get_pos().as_secs_f64())
            .unwrap_or(0.0)
    }

    #[allow(dead_code)]
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        let Some(p) = &self.player else {
            return Ok(());
        };
        seek_player(p, secs)
    }

    /// Clone of the player handle for performing seeks off the UI thread.
    pub fn player_handle(&self) -> Option<Arc<Player>> {
        self.player.clone()
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        if let Some(p) = &self.player {
            p.set_volume(self.volume);
        }
    }

    pub fn stop(&mut self) {
        if let Some(p) = &self.player {
            p.stop();
        }
        self.player = None;
        self.duration = 0.0;
        self.stream_error = None;
    }

    /// True once the queued source has finished playing.
    pub fn finished(&self) -> bool {
        self.player
            .as_ref()
            .map(|p| p.empty() && !p.is_paused())
            .unwrap_or(false)
    }

    /// A network stream error, if the current streaming source failed.
    pub fn stream_error(&self) -> Option<String> {
        self.stream_error.as_ref().and_then(|f| f())
    }
}

pub fn seek_player(player: &Player, secs: f64) -> Result<()> {
    player
        .try_seek(std::time::Duration::from_secs_f64(secs.max(0.0)))
        .map_err(|e| anyhow!("seek failed: {e:?}"))
}
