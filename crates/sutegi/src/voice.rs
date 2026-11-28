use std::fmt;
use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};
use std::str::FromStr;
use std::time::Duration;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContractError {
    InvalidId(&'static str),
    InvalidUtteranceKey,
    GenerationOverflow,
    InvalidAudioFormat,
    InvalidPcmPayload,
    InvalidDeliveryPolicy,
}

impl fmt::Display for ContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId(kind) => write!(formatter, "invalid {kind}"),
            Self::InvalidUtteranceKey => formatter.write_str("invalid utterance key"),
            Self::GenerationOverflow => formatter.write_str("generation exhausted"),
            Self::InvalidAudioFormat => formatter.write_str("invalid audio format"),
            Self::InvalidPcmPayload => formatter.write_str("invalid PCM payload"),
            Self::InvalidDeliveryPolicy => formatter.write_str("invalid delivery policy"),
        }
    }
}

impl std::error::Error for ContractError {}

fn valid_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

macro_rules! id_type {
    ($name:ident) => {
        #[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
                let value = value.into();
                if valid_id(&value, 128) {
                    Ok(Self(value))
                } else {
                    Err(ContractError::InvalidId(stringify!($name)))
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = ContractError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = ContractError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
    };
}

id_type!(CallId);
id_type!(LegId);
id_type!(ParticipantId);
id_type!(AgentSessionId);
id_type!(TurnId);

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct UtteranceKey(String);

impl UtteranceKey {
    pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
        let value = value.into();
        if value.len() >= 8 && valid_id(&value, 128) {
            Ok(Self(value))
        } else {
            Err(ContractError::InvalidUtteranceKey)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for UtteranceKey {
    type Err = ContractError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct GenerationId(u64);

impl GenerationId {
    pub const INITIAL: Self = Self(0);

    pub const fn get(self) -> u64 {
        self.0
    }

    pub fn next(self) -> Result<Self, ContractError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(ContractError::GenerationOverflow)
    }
}

impl From<u64> for GenerationId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnScope {
    pub call_id: CallId,
    pub leg_id: LegId,
    pub turn_id: TurnId,
    pub generation: GenerationId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentTurnScope {
    pub turn: TurnScope,
    pub agent_session_id: AgentSessionId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnCommand<S, T> {
    pub scope: S,
    pub payload: T,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnEvent<S, T> {
    pub scope: S,
    pub payload: T,
}

impl<S: PartialEq, T> TurnEvent<S, T> {
    pub fn is_stale(&self, current: &S) -> bool {
        self.scope.ne(current)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RealtimePolicy {
    max_frames: NonZeroUsize,
    frame_duration: Duration,
    max_delay: Duration,
}

impl RealtimePolicy {
    pub fn new(max_frames: NonZeroUsize, frame_duration: Duration) -> Result<Self, ContractError> {
        let frames =
            u32::try_from(max_frames.get()).map_err(|_| ContractError::InvalidDeliveryPolicy)?;
        let max_delay = frame_duration
            .checked_mul(frames)
            .filter(|delay| !delay.is_zero())
            .ok_or(ContractError::InvalidDeliveryPolicy)?;
        Ok(Self {
            max_frames,
            frame_duration,
            max_delay,
        })
    }

    pub const fn max_frames(&self) -> NonZeroUsize {
        self.max_frames
    }

    pub const fn frame_duration(&self) -> Duration {
        self.frame_duration
    }

    pub const fn max_delay(&self) -> Duration {
        self.max_delay
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrderedLosslessPolicy {
    max_bytes: NonZeroUsize,
    stall_timeout: Duration,
}

impl OrderedLosslessPolicy {
    pub fn new(max_bytes: NonZeroUsize, stall_timeout: Duration) -> Result<Self, ContractError> {
        if stall_timeout.is_zero() {
            return Err(ContractError::InvalidDeliveryPolicy);
        }
        Ok(Self {
            max_bytes,
            stall_timeout,
        })
    }

    pub const fn max_bytes(&self) -> NonZeroUsize {
        self.max_bytes
    }

    pub const fn stall_timeout(&self) -> Duration {
        self.stall_timeout
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeliveryPolicy {
    Realtime(RealtimePolicy),
    OrderedLossless(OrderedLosslessPolicy),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SampleFormat {
    S16Le,
}

impl SampleFormat {
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::S16Le => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioFormat {
    sample_rate_hz: NonZeroU32,
    channels: NonZeroU16,
    sample_format: SampleFormat,
    bytes_per_sample_frame: usize,
    bytes_per_second: usize,
}

impl AudioFormat {
    pub fn new(
        sample_rate_hz: u32,
        channels: u16,
        sample_format: SampleFormat,
    ) -> Result<Self, ContractError> {
        let sample_rate_hz =
            NonZeroU32::new(sample_rate_hz).ok_or(ContractError::InvalidAudioFormat)?;
        let channels = NonZeroU16::new(channels).ok_or(ContractError::InvalidAudioFormat)?;
        let bytes_per_sample_frame = usize::from(channels.get())
            .checked_mul(sample_format.bytes_per_sample())
            .ok_or(ContractError::InvalidAudioFormat)?;
        let bytes_per_second = bytes_per_sample_frame
            .checked_mul(sample_rate_hz.get() as usize)
            .ok_or(ContractError::InvalidAudioFormat)?;
        Ok(Self {
            sample_rate_hz,
            channels,
            sample_format,
            bytes_per_sample_frame,
            bytes_per_second,
        })
    }

    pub fn pcm_s16le_mono(sample_rate_hz: u32) -> Result<Self, ContractError> {
        Self::new(sample_rate_hz, 1, SampleFormat::S16Le)
    }

    pub const fn sample_rate_hz(self) -> u32 {
        self.sample_rate_hz.get()
    }

    pub const fn channels(self) -> u16 {
        self.channels.get()
    }

    pub const fn sample_format(self) -> SampleFormat {
        self.sample_format
    }

    pub const fn bytes_per_sample_frame(self) -> usize {
        self.bytes_per_sample_frame
    }

    pub const fn bytes_per_second(self) -> usize {
        self.bytes_per_second
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PcmFrame {
    format: AudioFormat,
    samples: Vec<u8>,
    sequence: u64,
    start_sample: u64,
    end_sample: u64,
}

impl PcmFrame {
    pub fn new(
        format: AudioFormat,
        samples: Vec<u8>,
        sequence: u64,
        start_sample: u64,
    ) -> Result<Self, ContractError> {
        if samples.is_empty()
            || !samples
                .len()
                .is_multiple_of(format.bytes_per_sample_frame())
            || samples.len() > format.bytes_per_second()
        {
            return Err(ContractError::InvalidPcmPayload);
        }
        let sample_count = u64::try_from(samples.len() / format.bytes_per_sample_frame())
            .map_err(|_| ContractError::InvalidPcmPayload)?;
        let end_sample = start_sample
            .checked_add(sample_count)
            .ok_or(ContractError::InvalidPcmPayload)?;
        Ok(Self {
            format,
            samples,
            sequence,
            start_sample,
            end_sample,
        })
    }

    pub const fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn samples(&self) -> &[u8] {
        &self.samples
    }

    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    pub const fn start_sample(&self) -> u64 {
        self.start_sample
    }

    pub const fn end_sample(&self) -> u64 {
        self.end_sample
    }

    pub fn sample_count(&self) -> u64 {
        self.end_sample - self.start_sample
    }

    pub fn duration(&self) -> Duration {
        let nanos = u128::from(self.sample_count()) * 1_000_000_000
            / u128::from(self.format.sample_rate_hz());
        Duration::from_nanos(nanos as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(generation: u64) -> TurnScope {
        TurnScope {
            call_id: CallId::new("call-1").expect("call"),
            leg_id: LegId::new("leg-1").expect("leg"),
            turn_id: TurnId::new("turn-1").expect("turn"),
            generation: GenerationId::from(generation),
        }
    }

    #[test]
    fn ids_and_utterance_keys_reject_ambiguous_input() {
        assert!(CallId::new("call-1").is_ok());
        assert!(CallId::new("").is_err());
        assert!(CallId::new("call 1").is_err());
        assert!(CallId::new("x".repeat(129)).is_err());
        assert!(UtteranceKey::new("turn-0001").is_ok());
        assert!(UtteranceKey::new("short").is_err());
    }

    #[test]
    fn generations_and_events_fail_closed() {
        let current = GenerationId::INITIAL.next().expect("next");
        assert_eq!(current.get(), 1);
        assert_eq!(
            GenerationId::from(u64::MAX).next(),
            Err(ContractError::GenerationOverflow)
        );
        let current_scope = scope(current.get());
        let event = TurnEvent {
            scope: current_scope.clone(),
            payload: "reply",
        };
        assert!(!event.is_stale(&current_scope));
        assert!(event.is_stale(&scope(current.next().expect("next").get())));
        let mut foreign = current_scope;
        foreign.call_id = CallId::new("call-2").expect("foreign call");
        assert!(event.is_stale(&foreign));
        let agent_scope = AgentTurnScope {
            turn: scope(1),
            agent_session_id: AgentSessionId::new("agent-1").expect("agent"),
        };
        let agent_event = TurnEvent {
            scope: agent_scope.clone(),
            payload: "agent reply",
        };
        assert!(!agent_event.is_stale(&agent_scope));
    }

    #[test]
    fn delivery_policies_expose_latency_and_stall_budgets() {
        let frames = NonZeroUsize::new(5).expect("frames");
        let realtime = RealtimePolicy::new(frames, Duration::from_millis(20)).expect("policy");
        assert_eq!(realtime.max_delay(), Duration::from_millis(100));
        assert!(RealtimePolicy::new(frames, Duration::ZERO).is_err());
        let bytes = NonZeroUsize::new(256).expect("bytes");
        let lossless = OrderedLosslessPolicy::new(bytes, Duration::from_secs(5)).expect("policy");
        assert_eq!(lossless.max_bytes(), bytes);
        assert!(OrderedLosslessPolicy::new(bytes, Duration::ZERO).is_err());
    }

    #[test]
    fn pcm_frames_validate_alignment_and_derive_time_from_samples() {
        let format = AudioFormat::pcm_s16le_mono(16_000).expect("format");
        let frame = PcmFrame::new(format, vec![0; 640], 9, 1_000).expect("frame");
        assert_eq!(frame.sample_count(), 320);
        assert_eq!(frame.end_sample(), 1_320);
        assert_eq!(frame.duration(), Duration::from_millis(20));
        assert!(PcmFrame::new(format, vec![0; 3], 0, 0).is_err());
        assert!(PcmFrame::new(format, Vec::new(), 0, 0).is_err());
        assert!(PcmFrame::new(format, vec![0; 2], 0, u64::MAX).is_err());
        let one_second = PcmFrame::new(format, vec![0; 32_000], 0, 0).expect("one second");
        assert_eq!(one_second.duration(), Duration::from_secs(1));
        assert!(PcmFrame::new(format, vec![0; 32_002], 0, 0).is_err());
        assert!(AudioFormat::pcm_s16le_mono(0).is_err());
        let cd = AudioFormat::pcm_s16le_mono(44_100).expect("CD rate");
        let cd_sample = PcmFrame::new(cd, vec![0; 2], 0, 0).expect("CD sample");
        assert_eq!(cd_sample.duration(), Duration::from_nanos(22_675));
        let stereo = AudioFormat::new(48_000, 2, SampleFormat::S16Le).expect("stereo");
        let stereo_frame = PcmFrame::new(stereo, vec![0; 3_840], 0, 0).expect("stereo frame");
        assert_eq!(stereo_frame.sample_count(), 960);
        assert_eq!(stereo_frame.duration(), Duration::from_millis(20));
        assert!(PcmFrame::new(stereo, vec![0; 2], 0, 0).is_err());
        assert!(AudioFormat::new(48_000, 0, SampleFormat::S16Le).is_err());
    }
}
