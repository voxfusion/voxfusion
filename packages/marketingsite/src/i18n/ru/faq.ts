export const faq = {
	"faq.tag": "FAQ",
	"faq.contact.github": "Ask on GitHub",
	"faq.item1.question": "Is VoxFusion free?",
	"faq.item1.answer":
		"VoxFusion is free and open source under the MIT License. You need no subscription and no account to use it.",
	"faq.item2.question": "How does VoxFusion differ from built-in dictation?",
	"faq.item2.answer":
		"VoxFusion transcribes locally with Whisper, TinyASR, Parakeet, or Qwen3-ASR and keeps a searchable history you can turn off at any time. It applies your custom dictionary to names and terms, supports styles with Whisper or optional on-device text cleanup, and includes Command Mode for voice edits through your local AI CLI.",
	"faq.item3.question": "Does VoxFusion work in any app?",
	"faq.item3.answer":
		"If you can type in an app, you can dictate into it without plugins. VoxFusion types your words directly at the cursor. On macOS, it uses paste for multiline text in supported terminals and when needed to preserve line breaks or tabs.",
	"faq.item4.question": "Does VoxFusion work without an internet connection?",
	"faq.item4.answer":
		"After you download a model once, dictation works completely offline. TinyASR models are about 32 MB to 37 MB, and Whisper models range from about 148 MB to 1.5 GB. On macOS, Parakeet models are about 541 MB to 745 MB, and Qwen3-ASR models are about 631 MB to 1.49 GB. Optional Command Mode calls whichever local AI CLI you choose, which connects to its own provider.",
	"faq.item5.question": "Which operating systems does VoxFusion support?",
	"faq.item5.answer":
		"VoxFusion supports Apple Silicon and Intel Macs with macOS 11 Big Sur or later, and 64-bit Windows 10 (1903+) or Windows 11 on CPUs with AVX2, FMA, F16C, and BMI2. Transcription runs fastest on Apple Silicon, and Parakeet and Qwen3-ASR are currently macOS-only.",
	"faq.item6.question": "Why does VoxFusion ask for permissions on macOS?",
	"faq.item6.answer":
		"macOS requires microphone access to record your voice and Accessibility permission to insert text into other apps. Optional features also request System Audio Recording (to muffle other apps while you speak) and Automation (to detect browser domains for per-site rules). VoxFusion uses your microphone only while you record.",
	"faq.item7.question": "How does Command Mode work, and does it upload my audio?",
	"faq.item7.answer":
		"Speech recognition still runs locally, so your audio never leaves your device. Command Mode sends only your transcribed instruction, any selected text, the active app or site name, and optional macOS screen context (off by default) directly to Claude Code, Codex CLI, or Antigravity CLI on your computer. VoxFusion disables tools, hooks, and MCP, and VoxFusion servers never proxy, receive, or store your prompts or outputs.",
} as const;
