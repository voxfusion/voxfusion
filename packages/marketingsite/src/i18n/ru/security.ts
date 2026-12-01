export const security = {
	"security.title": "Security",
	"security.meta.description":
		"Learn how VoxFusion protects your data with on-device transcription, local-only storage, and Apple-notarized macOS builds with no server-side audio processing.",
	"security.lastUpdated": "Last updated: December 1, 2026",
	"security.intro":
		"VoxFusion treats user data protection as a priority. VoxFusion is a local-first application that transcribes audio on your Mac or Windows PC so audio never leaves your device. This document describes our measures under Federal Law No. 149-FZ dated July 27, 2006 “On Information, Information Technologies, and Information Protection.”",
	"security.section1.title": "1. Security architecture",
	"security.section1.p1":
		"1.1. Speech recognition runs on the User’s device with a local model. The Service never transmits audio data over the network.",
	"security.section1.p2":
		"1.2. The Service stores transcribed text only on the User’s device, and the Operator runs no server-side component that receives audio or transcribed text. If the User invokes optional Command Mode, VoxFusion hands the text prompt directly to the local AI CLI the User chose in Command settings—or, if none has been chosen yet, the first installed and signed-in CLI among Claude Code, Codex CLI, and Antigravity CLI (never audio)—which may transmit that text to its own AI provider under that provider’s terms.",
	"security.section1.p3":
		"1.3. The app requests only the permissions it needs: microphone access to record, and on macOS Accessibility permission to insert text into other apps. Optional macOS features may also request System Audio Recording (to muffle other apps while recording) and Automation / Apple Events (to read the active browser tab domain for per-site dictionaries and styles).",
	"security.section2.title": "2. Data protection at rest",
	"security.section2.p1":
		"2.1. VoxFusion stores the local transcription database in your user data directory (~/Library/Application Support/io.voxfusion.app on macOS; %LOCALAPPDATA%\\io.voxfusion.app on Windows), where operating-system file permissions protect it.",
	"security.section2.p2":
		"2.2. VoxFusion stores the custom dictionary and app settings locally on the device.",
	"security.section2.p3":
		"2.3. By default, VoxFusion saves audio recordings locally inside the recordings subfolder of its user data directory (~/Library/Application Support/io.voxfusion.app/recordings on macOS; %LOCALAPPDATA%\\io.voxfusion.app\\recordings on Windows). The app links each recording to its entry in transcription history, keeps only the latest 20 recordings, deletes older recordings automatically after each successful transcription, and keeps any recording from a failed transcription so you can retry it. You can turn off saving new transcriptions and recordings at any time in Settings → Privacy → Save transcription history; while off, temporary recordings are discarded immediately after transcription (including failed attempts).",
	"security.section2.p4":
		"2.4. Delete an entry on the Home screen to delete that transcription and its recording. Open Settings → Privacy → Clear History to delete every saved transcription and recording on the device. Wait until any active dictation finishes before you clear history, because if history saving is enabled the app keeps the active recording and saves its transcription when it finishes. The app removes deleted recordings directly from disk instead of moving them to the Trash or Recycle Bin. If you remove the app alone, recordings and history stay on disk. To remove all local data, delete ~/Library/Application Support/io.voxfusion.app and ~/Library/Logs/io.voxfusion.app on macOS, or %LOCALAPPDATA%\\io.voxfusion.app on Windows.",
	"security.section3.title": "3. Application security",
	"security.section3.p1":
		"3.1. macOS release builds are signed with an Apple developer certificate and notarized by Apple. Windows release builds are published from public GitHub Actions workflows and are not currently code-signed.",
	"security.section3.p2":
		"3.2. On macOS, VoxFusion checks for updates over HTTPS, asks for your confirmation before downloading and installing an update, and verifies each update archive’s cryptographic signature. On Windows, updates are installed manually by downloading a new release from GitHub.",
	"security.section3.p3":
		"3.3. The app runs as a standard user process with no administrator privileges required to install or operate.",
	"security.section4.title": "4. Incident response",
	"security.section4.p1":
		"4.1. If you discover a security vulnerability, please report it to security@voxfusion.io.",
	"security.section4.p2":
		"4.2. We confirm receipt within 24 hours, provide an assessment within 72 hours, and issue fixes for critical vulnerabilities as quickly as possible.",
	"security.section5.title": "5. Compliance",
	"security.section5.p1":
		"5.1. Because our servers process no personal data, the Service minimizes data-processing risk by design.",
	"security.section5.p2": "5.2. Send security inquiries to security@voxfusion.io.",
} as const;
