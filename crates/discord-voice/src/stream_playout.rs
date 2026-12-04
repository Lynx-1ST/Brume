//! Bridge stream/call ticks without cutting PCM during ordinary scheduling bursts.
use crate::PlaybackFrame;
use std::{collections::VecDeque, sync::mpsc::Receiver};

const MAX_STREAMS: usize = client_core::voice::MAX_WATCHED_STREAMS;
/// Frames each stream keeps queued before it starts, and the backlog a late tick trims back to.
const HEADROOM: usize = 3;

struct Source {
	session: Option<crate::Presentation>,
	pending: VecDeque<PlaybackFrame>,
	started: bool,
}
#[derive(Default)]
pub(crate) struct Playout {
	sources: Vec<Source>,
	stats: [u64; 2],
	gain: crate::limiter::Ramp,
}
impl Playout {
	pub fn take_stats(&mut self) -> [u64; 2] {
		std::mem::take(&mut self.stats)
	}
	pub fn next(
		&mut self,
		source: &Receiver<PlaybackFrame>,
		volume: u16,
		enabled: bool,
		stalled: bool,
	) -> Option<PlaybackFrame> {
		let muted = volume == 0 && self.gain.is_silent();
		self.sources.retain(|source| {
			source
				.session
				.as_ref()
				.is_none_or(crate::Presentation::is_current)
		});
		for _ in 0..8 * MAX_STREAMS {
			let Ok(frame) = source.try_recv() else { break };
			if !enabled || muted || !frame.is_current() {
				continue;
			}
			let index =
				self.sources
					.iter()
					.position(|source| match (&source.session, &frame.session) {
						(Some(a), Some(b)) => a.same_source(b),
						(None, None) => true,
						_ => false,
					});
			let index = match index {
				Some(index) => index,
				None if self.sources.len() < MAX_STREAMS => {
					self.sources.push(Source {
						session: frame.session.clone(),
						pending: VecDeque::new(),
						started: false,
					});
					self.sources.len() - 1
				}
				None => {
					self.stats[0] += 1;
					continue;
				}
			};
			let pending = &mut self.sources[index].pending;
			if pending.len() == 8 {
				pending.pop_front();
				self.stats[0] += 1;
			}
			pending.push_back(frame);
		}
		// Turning the volume to zero fades the playing frame out first; the next tick
		// flushes. Disabled playback flushes at once.
		if !enabled || muted {
			self.sources.clear();
			// After a fade to zero, keep the gain there so raising the volume fades in.
			if !muted {
				self.gain.reset();
			}
			return None;
		}
		// A late tick says this client was busy, not that the queued stream audio went stale.
		// Emptying the queue would cost `HEADROOM` frames of silence to build back up, for
		// frames that are still perfectly playable. Drop only the backlog that accumulated
		// while this loop was away, so added delay stays bounded and playback keeps going.
		if stalled {
			for source in &mut self.sources {
				while source.pending.len() > HEADROOM {
					source.pending.pop_front();
					self.stats[0] += 1;
				}
			}
		}
		let mut output: Option<PlaybackFrame> = None;
		for source in &mut self.sources {
			source.pending.retain(PlaybackFrame::is_current);
			// Each stream retains its own 40 ms scheduling headroom and sample order.
			if !source.started && source.pending.len() < HEADROOM {
				continue;
			}
			let Some(frame) = source.pending.pop_front() else {
				self.stats[1] += u64::from(source.started);
				source.started = false;
				continue;
			};
			source.started = true;
			if let Some(output) = &mut output {
				// A mono source contributes equally to both channels, so widen the running mix
				// before adding to it. Taken before the left channel changes, or the right would
				// inherit this frame twice.
				let base = output.right.unwrap_or(output.samples);
				let incoming = frame.right.unwrap_or(frame.samples);
				for (out, sample) in output.samples.iter_mut().zip(frame.samples) {
					*out += if sample.is_finite() { sample } else { 0.0 };
				}
				let existing = output.right.insert(base);
				for (out, sample) in existing.iter_mut().zip(incoming) {
					*out += if sample.is_finite() { sample } else { 0.0 };
				}
				for tag in frame.presentations() {
					output.push_presentation(tag.clone());
				}
				output.session = None;
			} else {
				let mut frame = frame;
				for sample in &mut frame.samples {
					if !sample.is_finite() {
						*sample = 0.0;
					}
				}
				if let Some(right) = &mut frame.right {
					for sample in right {
						if !sample.is_finite() {
							*sample = 0.0;
						}
					}
				}
				output = Some(frame);
			}
		}
		let target = crate::limiter::gain(volume);
		if let Some(output) = &mut output {
			for (index, sample) in output.samples.iter_mut().enumerate() {
				*sample *= self.gain.at(target, index);
			}
			if let Some(right) = &mut output.right {
				for (index, sample) in right.iter_mut().enumerate() {
					*sample *= self.gain.at(target, index);
				}
			}
			self.gain.finish(target);
		} else {
			self.gain.reset();
		}
		output
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn session_queues_survive_alternating_participants_and_retired_mixes_expire() {
		use std::{sync::Arc, time::Instant};
		let sessions: Vec<_> = (0..MAX_STREAMS)
			.map(|_| Arc::new(crate::presentation::Clock::default()))
			.collect();
		let participants: Vec<_> = (0..MAX_STREAMS * crate::presentation::MAX_SOURCES)
			.map(|_| Arc::new(crate::presentation::Clock::default()))
			.collect();
		let (send, receive) = std::sync::mpsc::sync_channel(8 * MAX_STREAMS);
		let mut playout = Playout::default();
		let now = Instant::now();
		for tick in 0..3 {
			for (index, session) in sessions.iter().enumerate() {
				let mut frame = PlaybackFrame::from([0.1; 960]);
				frame.session = Some(session.stamp(now));
				for offset in 0..crate::presentation::MAX_SOURCES {
					frame.push_presentation(
						participants[index * crate::presentation::MAX_SOURCES
							+ (offset + tick) % crate::presentation::MAX_SOURCES]
							.stamp(now),
					);
				}
				send.send(frame).unwrap();
			}
		}
		let mut mixed = None;
		for _ in 0..3 {
			let frame = playout.next(&receive, 100, true, false).unwrap();
			assert!((frame.samples[0] - 0.4).abs() < 0.00001);
			assert_eq!(
				frame.presentations().count(),
				MAX_STREAMS * crate::presentation::MAX_SOURCES
			);
			assert_eq!(playout.sources.len(), MAX_STREAMS);
			mixed = Some(frame);
		}
		let mixed = mixed.unwrap();
		let with_call = PlaybackFrame::mix(Some([0.2; 960]), Some(mixed.clone())).unwrap();
		for clock in sessions.iter().chain(&participants) {
			clock.reset();
		}
		assert!(!mixed.is_current());
		assert!(PlaybackFrame::mix(None, Some(mixed)).is_none());
		assert!(with_call.is_current());
		assert!(PlaybackFrame::mix(None, Some(with_call)).is_some());
	}

	#[test]
	fn concurrent_stream_audio_mixes_samples_and_preserves_independent_clocks() {
		use std::{sync::Arc, time::Instant};
		let clocks: Vec<_> = (0..MAX_STREAMS)
			.map(|_| Arc::new(crate::presentation::Clock::default()))
			.collect();
		let (send, receive) = std::sync::mpsc::sync_channel(8 * MAX_STREAMS);
		let mut playout = Playout::default();
		let at = Instant::now();
		for n in 0..3 {
			for (index, clock) in clocks.iter().enumerate() {
				send.send(PlaybackFrame {
					session: Some(clock.stamp(at)),
					samples: [(index + n + 1) as f32 / 100.0; 960],
					right: None,
					presentation: Some(clock.stamp(at)),
					additional_presentations: std::array::from_fn(|_| None),
					has_call_audio: false,
					lead: crate::presentation::Lead::Same,
				})
				.unwrap();
			}
		}
		let frame = playout.next(&receive, 100, true, false).unwrap();
		assert!((frame.samples[0] - 0.1).abs() < 0.00001);
		let tags: Vec<_> = frame
			.presentation
			.iter()
			.chain(frame.additional_presentations.iter().flatten())
			.collect();
		assert_eq!(tags.len(), MAX_STREAMS);
		for (tag, clock) in tags.iter().zip(&clocks) {
			assert!(tag.same_source(&clock.stamp(at)));
		}
		clocks[1].reset();
		let frame = playout.next(&receive, 100, true, false).unwrap();
		assert!((frame.samples[0] - 0.11).abs() < 0.00001);
		assert_eq!(playout.sources.len(), MAX_STREAMS - 1);
		clocks[0].reset();
		assert!(
			PlaybackFrame::mix(None, Some(frame)).is_some(),
			"retiring the first source must preserve other mixed streams"
		);
		// Turning volume to zero fades out one playing frame before flushing on the next tick.
		let faded = playout.next(&receive, 0, true, false).unwrap();
		assert_eq!(faded.samples[959], 0.0);
		assert!(playout.next(&receive, 0, true, false).is_none());
		assert!(playout.sources.is_empty());
	}

	#[test]
	fn retired_stream_frames_do_not_delay_or_mix_with_the_replacement() {
		let clock = std::sync::Arc::new(crate::presentation::Clock::default());
		let (send, receive) = std::sync::mpsc::sync_channel(8);
		let mut playout = Playout::default();
		for _ in 0..3 {
			send.send(PlaybackFrame {
				session: None,
				samples: [0.8; 960],
				right: None,
				presentation: Some(clock.stamp(std::time::Instant::now())),
				additional_presentations: std::array::from_fn(|_| None),
				has_call_audio: false,
				lead: crate::presentation::Lead::Same,
			})
			.unwrap();
		}
		assert_eq!(
			playout.next(&receive, 100, true, false).unwrap().samples[0],
			0.8
		);
		clock.reset();
		assert!(playout.next(&receive, 100, true, false).is_none());
		for _ in 0..3 {
			send.send([0.2; 960].into()).unwrap();
		}
		assert_eq!(
			playout.next(&receive, 100, true, false).unwrap().samples[0],
			0.2
		);
		// Muting a playing stream fades it across one frame before it stops, and
		// unmuting fades it back in.
		let fade = playout.next(&receive, 0, true, false).unwrap().samples;
		assert!(fade[0] > 0.19 && fade[959] == 0.0);
		send.send([0.2; 960].into()).unwrap();
		assert!(playout.next(&receive, 0, true, false).is_none());
		for _ in 0..3 {
			send.send([0.2; 960].into()).unwrap();
		}
		let back = playout.next(&receive, 100, true, false).unwrap().samples;
		assert!(back[0] < 0.01 && back[959] == 0.2);
	}
	#[test]
	fn scheduler_bursts_preserve_sample_order_and_a_continuous_output_cadence() {
		let (send, receive) = std::sync::mpsc::sync_channel(8);
		let mut playout = Playout::default();
		let mut expected = 0;
		for tick in 0..100u32 {
			let first = if tick % 10 == 7 { tick - 2 } else { tick };
			if !(5..7).contains(&(tick % 10)) {
				for n in first..=tick {
					send.send(([n as f32 / 100.0; 960]).into()).unwrap();
				}
			}
			let frame = playout.next(&receive, 100, true, false);
			if let Some(frame) = frame {
				assert_eq!((frame.samples[0] * 100.0).round() as u32, expected);
				expected += 1;
			} else {
				assert!(tick < 2, "a sub-stall scheduling burst interrupted PCM");
			}
		}
		assert!(playout.next(&receive, 0, false, false).is_none());
		assert!(playout.sources.is_empty());
		// A late tick trims the backlog it caused instead of emptying the queue: playback
		// continues from the newest `HEADROOM` frames rather than restarting from silence.
		for n in 0..6u32 {
			send.send([n as f32 / 100.0; 960].into()).unwrap();
		}
		let frame = playout
			.next(&receive, 100, true, true)
			.expect("a late tick must not interrupt playable stream audio");
		assert_eq!(
			(frame.samples[0] * 100.0).round() as u32,
			3,
			"the backlog older than the headroom is dropped, not the headroom itself"
		);
	}
}
