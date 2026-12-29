export const features = {
	"features.window.alt":
		"The VoxFusion window with Home, Dictionary, Style, and Command in the sidebar, showing searchable recent transcriptions with timestamps and duration.",
	"features.offline.label": "Offline",
	"features.offline.text":
		"Whisper and TinyASR run locally on macOS and Windows, with Parakeet and Qwen3-ASR also available on Mac. After you download a model, VoxFusion works without an internet connection.",
	"features.languages.label": "Languages",
	"features.languages.text":
		"Whisper supports 99 languages, Qwen3-ASR supports 30, and Parakeet supports 25 European languages. TinyASR models are about 35 MB each and cover nine languages. Choose from compact or full-size models.",
	"features.dictionary.label": "Dictionary",
	"features.dictionary.text":
		"Add names and custom terms globally, or for specific apps and sites, so VoxFusion spells them correctly.",
	"features.private.label": "Private",
	"features.private.text":
		"Dictation audio and text stay on your device, and you can turn off history saving at any time. Usage analytics respect DO_NOT_TRACK and never include what you speak.",
	"command.label": "Command Mode",
	"command.lead":
		"Press Ctrl+Shift+Space to rewrite selected text or draft a reply from any app, using the local AI CLI already signed in on your machine.",
	"command.window.alt":
		"The VoxFusion Command page with Claude Code selected as the CLI provider, showing model, reasoning effort, and speed controls.",
	"command.cli.label": "Your CLI",
	"command.cli.text":
		"Works with Claude Code, Codex CLI, and Antigravity CLI through your existing login. No API keys in VoxFusion and no cloud proxy.",
	"command.isolated.label": "Text only",
	"command.isolated.text":
		"Speech recognition still runs locally. VoxFusion disables tools, hooks, and MCP so the CLI returns plain text only.",
	"command.safePaste.label": "Safe paste",
	"command.safePaste.text":
		"Before inserting, VoxFusion checks that the same window and editable field still have focus. If focus moved, or on Windows fields without direct edit replacement, it shows a copy button instead.",
} as const;
