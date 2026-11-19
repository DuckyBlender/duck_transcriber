use teloxide::types::{FileMeta, Message};
use teloxide::utils::command::BotCommands;

#[derive(BotCommands, Clone)]
#[command(
    rename_rule = "lowercase",
    description = "Send a voice message or video note to transcribe it. Reply to a summary or translation with a question to ask about the recording (in groups, end it with ? or mention the bot); in DMs, transcripts too."
)]
pub enum BotCommand {
    #[command(description = "display this text")]
    Help,
    #[command(description = "welcome message")]
    Start,
    #[command(description = "transcribe the replied audio")]
    Transcribe,
    #[command(
        description = "transcribe the replied audio with Fluid Speech Pro instead of Whisper"
    )]
    Fluid,
    #[command(description = "transcribe & translate the replied audio file in English.", aliases = ["english", "en"])]
    Translate,
    #[command(description = "summarize the replied audio message")]
    Summarize,
    #[command(description = "summarize the replied audio message like a caveman")]
    Caveman,
    #[command(description = "clean up the replied audio (removes noise and echo)", aliases = ["cleanup"])]
    Enhance,
    #[command(description = "show privacy policy")]
    Privacy,
    #[command(description = "show current rate limit", aliases = ["ratelimits", "ratelimit"])]
    Limits,
    #[command(description = "show donation addresses")]
    Donate,
}

/// What the bot does with a recording. Each task has its own cache slot.
#[derive(strum::Display, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskType {
    #[strum(to_string = "transcribe")]
    Transcribe,
    #[strum(to_string = "fluid")]
    Fluid,
    #[strum(to_string = "translate")]
    Translate,
    #[strum(to_string = "summarize")]
    Summarize,
    #[strum(to_string = "caveman")]
    Caveman,
    #[strum(to_string = "enhance")]
    Enhance,
}

/// The file of the voice message, video note, video or audio file in `message`.
/// The duration next to it is left out on purpose: the sender's app sets it, so
/// it can be 0 or anything else.
pub fn audio_file(message: &Message) -> Option<&FileMeta> {
    message
        .voice()
        .map(|voice| &voice.file)
        .or_else(|| message.video_note().map(|note| &note.file))
        .or_else(|| message.video().map(|video| &video.file))
        .or_else(|| message.audio().map(|audio| &audio.file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_mentions_follow_up_questions_above_the_commands() {
        let help = BotCommand::descriptions().to_string();
        assert!(help.starts_with("Send a voice message"), "{help}");
        assert!(help.contains("with a question"));
        assert!(help.contains("/help"));
    }
}
