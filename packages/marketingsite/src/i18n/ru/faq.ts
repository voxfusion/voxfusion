export const faq = {
	"faq.tag": "FAQ",
	"faq.contact.github": "Ask on GitHub",
	"faq.item1.question": "Is VoxFusion free?",
	"faq.item1.answer":
		"VoxFusion is free and open source under the MIT License. You need no subscription and no account to use it.",
	"faq.item2.question": "How does VoxFusion differ from built-in dictation?",
	"faq.item2.answer":
		"VoxFusion transcribes locally with Whisper, Parakeet, or Qwen3-ASR and keeps a searchable history you can turn off at any time. It applies your custom dictionary to names and terms. With Whisper, you can also adjust the tone globally or per app and website.",
	"faq.item3.question": "Does VoxFusion work in any app?",
	"faq.item3.answer":
		"If you can type in an app, you can dictate into it with no plugins. On macOS, VoxFusion pastes at the cursor and restores your previous clipboard; on Windows, it types Unicode characters directly.",
	"faq.item4.question": "Does VoxFusion work without an internet connection?",
	"faq.item4.answer":
		"After you download a model once, VoxFusion works completely offline. Whisper models range from about 148 MB to 1.5 GB. On macOS, Parakeet models are about 541 MB to 745 MB, and Qwen3-ASR models are about 631 MB to 1.49 GB.",
	"faq.item5.question": "Which operating systems does VoxFusion support?",
	"faq.item5.answer":
		"VoxFusion supports Apple Silicon and Intel Macs with macOS 11 Big Sur or later, and 64-bit Windows 10 (1903+) or Windows 11 on CPUs with AVX2, FMA, F16C, and BMI2. Transcription runs fastest on Apple Silicon, and Parakeet and Qwen3-ASR are currently macOS-only.",
	"faq.item6.question": "Why does VoxFusion ask for permissions on macOS?",
	"faq.item6.answer":
		"macOS requires microphone access to record your voice and Accessibility permission to insert text into other apps. Optional features also request System Audio Recording (to muffle other apps while you speak) and Automation (to detect browser domains for per-site rules). VoxFusion uses your microphone only while you record.",
} as const;
