export const landing = {
	"landing.kicker": "Free, open-source dictation for Mac & Windows",
	"landing.title": "Dictation that never leaves your computer.",
	"landing.lede":
		"Hold a key and speak. VoxFusion turns the sound into text on your own machine and types it wherever your cursor is, in any app, with or without a connection.",
	"landing.cta.download": "Download",
	"landing.cta.mac": "Download for Mac",
	"landing.cta.windows": "Download for Windows",
	"landing.cta.platforms": "All downloads",
	"landing.cta.source": "Source on GitHub",
	"landing.spectrum.caption":
		"How a model hears speech: a log-Mel spectrogram, time left to right, pitch bottom to top. VoxFusion computes it on your computer and turns it into text there.",
	"landing.spectrum.axis": "log-Mel spectrogram · 16 kHz · on-device",
	"landing.spectrum.live": "Illustration",

	"landing.path.tag": "The boundary",
	"landing.path.title": "Everything happens inside this line.",
	"landing.path.lede":
		"From the microphone to the text at your cursor, every step runs on your computer. Nothing you say is sent anywhere to be transcribed.",
	"landing.path.box": "Your computer",
	"landing.path.mic": "Microphone",
	"landing.path.mic.text": "Listens only while you hold the key, or between two presses of it.",
	"landing.path.model": "Speech model",
	"landing.path.model.text": "Whisper, Parakeet or Qwen3-ASR, downloaded once.",
	"landing.path.polish": "Dictionary & style",
	"landing.path.polish.text": "Your names and terms, and the tone you chose for this app.",
	"landing.path.cursor": "Your cursor",
	"landing.path.cursor.text": "Typed into the app you were using. Any app.",
	"landing.path.outside": "The internet",
	"landing.path.outside.text": "Not needed once a model is downloaded.",
	"landing.path.exception":
		"The one optional exception is Command Mode: it hands your transcribed instruction, never your audio, to the AI CLI you chose.",

	"landing.models.tag": "Models",
	"landing.models.title": "Pick the voice model that fits your machine.",
	"landing.models.engine": "Engine",
	"landing.models.platforms": "Runs on",
	"landing.models.languages": "Languages",
	"landing.models.size": "Download",
	"landing.models.whisper.platforms": "Mac & Windows",
	"landing.models.whisper.languages": "99",
	"landing.models.whisper.size": "≈148 MB – 1.5 GB",
	"landing.models.parakeet.platforms": "Mac",
	"landing.models.parakeet.languages": "25 European",
	"landing.models.parakeet.size": "≈541 – 745 MB",
	"landing.models.qwen.platforms": "Mac",
	"landing.models.qwen.languages": "30",
	"landing.models.qwen.size": "≈631 MB – 1.49 GB",
	"landing.models.note": "Transcription runs fastest on Apple Silicon.",

	"landing.app.tag": "The app",
	"landing.app.title": "Quiet until you need it.",
	"landing.app.history.title": "History",
	"landing.app.history.text":
		"Every dictation, searchable, on your computer. Turn it off whenever you like.",
	"landing.app.dictionary.title": "Dictionary",
	"landing.app.dictionary.text":
		"Names and terms spelled your way, globally or for one app or website.",
	"landing.app.style.title": "Style",
	"landing.app.style.text":
		"Professional, Casual, or Agents for coding tools. With Whisper, or with on-device cleanup that drops filler words.",
	"landing.app.keys.title": "Two ways to talk",
	"landing.app.keys.text":
		"Hold Right ⌘ (Right Ctrl on Windows) while you speak, or press Left ⌃ + Left ⌥ to go hands-free. Both can be changed.",

	"landing.command.tag": "Command Mode",
	"landing.command.title": "Speak an instruction, not just words.",
	"landing.command.flow":
		"Your voice is transcribed locally first. Only the text of your instruction, any selected text, the app or site name and, if you turn it on, macOS screen context go to the CLI, straight from your computer.",

	"landing.privacy.tag": "Privacy, specifically",
	"landing.privacy.1": "Audio and transcripts are stored only on your device, if at all.",
	"landing.privacy.2":
		"Clearing history deletes the recordings and overwrites the deleted text in the database.",
	"landing.privacy.3":
		"Usage analytics never include what you say, and DO_NOT_TRACK turns them off.",
	"landing.privacy.4": "The whole app is open source under the MIT License.",
	"landing.privacy.link": "Read the privacy policy",

	"landing.faq.tag": "FAQ",
	"landing.faq.title": "Questions",

	"landing.end.title": "Keep your voice at home.",
	"landing.end.requirements":
		"Requires macOS 11 Big Sur or later on Apple Silicon or Intel, or 64-bit Windows 10 (1903+) or 11 on a CPU with AVX2. The app asks before installing updates.",
} as const;
