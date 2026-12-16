export const privacy = {
	"privacy.title": "Privacy Policy",
	"privacy.meta.description":
		"Read the VoxFusion Privacy Policy. Speech recognition runs on your device, and we never collect, transmit, or store your audio or transcribed text—optional Command Mode sends text only to your local AI CLI.",
	"privacy.lastUpdated": "Last updated: December 16, 2026",
	"privacy.intro":
		"VoxFusion is a local-first application, and voice transcription runs on your Mac or Windows PC. We do not collect, transmit, or store your audio recordings or transcribed text on any server. If you invoke optional Command Mode, VoxFusion passes your locally transcribed instruction and relevant text context directly to the local AI CLI you choose on your device, which may transmit that text to its own provider under that provider’s terms. This Privacy Policy explains the limited data we process. This Policy follows Federal Law No. 152-FZ dated July 27, 2006 “On Personal Data” and other applicable laws of the Russian Federation.",
	"privacy.section1.title": "1. General provisions",
	"privacy.section1.p1":
		"1.1. The personal data operator is Individual Entrepreneur Grigoriy Alekseevich Tokarev (the “Operator”).",
	"privacy.section1.p2":
		"1.2. This Policy applies to all personal data the Operator may receive from the User while the User uses the Service.",
	"privacy.section1.p3":
		"1.3. Use of the Service constitutes the User’s unconditional acceptance of this Policy.",
	"privacy.section2.title": "2. What we do NOT collect",
	"privacy.section2.p1":
		"2.1. Audio recordings stay on your device. Your device processes and stores your microphone audio locally, and VoxFusion never uploads or transmits it to the Operator.",
	"privacy.section2.p2":
		"2.2. VoxFusion stores transcribed text only on your device. The app never sends this text to the Operator, and the Operator cannot read it.",
	"privacy.section2.p3":
		"2.3. VoxFusion stores your custom dictionary, app settings, and transcription history only on your device.",
	"privacy.section2.p4": "2.4. We do not require an account, email, or any sign-up.",
	"privacy.section3.title": "3. What we do process",
	"privacy.section3.p1":
		"3.1. Release builds send pseudonymous product-usage events (such as page views, feature usage, and app version) and sanitized error and crash reports (exception kinds, redacted diagnostic messages, panic file and line locations, and stack traces without raw panic payload text or user directory paths) to PostHog in the European Union. These events contain diagnostic metadata only, with no audio, no transcribed text, and no dictated content. Your audio recordings never leave your device, and your dictated text stays on your device unless you invoke Command Mode with an external AI CLI (see Section 6.2).",
	"privacy.section3.p2":
		"3.2. To count unique installations, the app stores a random pseudonymous identifier (a “distinct_id”) in a local analytics_id file inside the app’s data folder on your device. The app does not derive this identifier from your name, email, or other identity data, and we never link it to you.",
	"privacy.section3.p3":
		"3.3. VoxFusion respects Do Not Track. Set the DO_NOT_TRACK=1 environment variable to disable app analytics, error tracking, and automatic background update checks; the website respects your browser’s Do Not Track setting.",
	"privacy.section3.p4":
		"3.4. The voxfusion.io website uses Umami, a privacy-focused analytics service, to collect anonymous aggregate visit statistics.",
	"privacy.section3.p5":
		"3.5. If you contact us at hello@voxfusion.io, we process the contents of your message to reply.",
	"privacy.section4.title": "4. Purposes of processing",
	"privacy.section4.p1":
		"4.1. We process data to improve Service quality, fix errors, and understand aggregate usage.",
	"privacy.section4.p2":
		"4.2. We process data to provide technical support to users who contact us.",
	"privacy.section4.p3":
		"4.3. We process data to comply with legal requirements of the Russian Federation.",
	"privacy.section5.title": "5. Legal bases for processing",
	"privacy.section5.p1":
		"5.1. The Operator processes analytics events and support correspondence under its legitimate interests (Article 6, Clause 1, Subclause 7 of Federal Law No. 152-FZ). The Operator also relies on the data subject’s consent (Article 6, Clause 1, Subclause 1).",
	"privacy.section6.title": "6. Transfer of data to third parties",
	"privacy.section6.p1":
		"6.1. The Operator never transfers your audio recordings or transcribed text to any third party. For standard dictation, your audio and transcribed text never leave your device.",
	"privacy.section6.p2":
		"6.2. Optional Command Mode: When you trigger Command Mode, speech recognition still runs locally on your device and your audio never leaves your device. VoxFusion passes your transcribed instruction, any selected text, the active application name and browser domain (when available), and—only if you explicitly enable Screen Context in Command settings (off by default, macOS only)—visible text from the active window directly to the local AI CLI you select in Command settings—or, if you have not chosen one yet, the first installed and signed-in CLI among Claude Code, Codex CLI, and Antigravity CLI. That CLI operates under your own account and may transmit that text to its respective AI provider under that provider’s privacy policy and terms; the Operator does not proxy, receive, or store Command Mode prompts or outputs. VoxFusion skips reading selected text and Screen Context in password fields, Secure Keyboard Entry, and known password managers.",
	"privacy.section6.p3":
		"6.3. PostHog (in the European Union) processes app analytics and error-tracking events, and Umami processes website visit statistics. Each provider acts as a processor on the Operator’s behalf under a data processing agreement. Neither provider ever receives your audio recordings, transcriptions, or Command Mode prompts and outputs.",
	"privacy.section6.p4":
		"6.4. We do not sell, exchange, or share personal data with third parties for marketing purposes.",
	"privacy.section6.p5":
		"6.5. The Operator discloses data to authorized government authorities when Russian law requires disclosure.",
	"privacy.section7.title": "7. Data retention",
	"privacy.section7.p1":
		"7.1. By default, VoxFusion saves audio recordings locally on your device alongside the transcription history, keeping only the latest 20 recordings and deleting older recordings automatically after each successful transcription. It also keeps a recording from a failed transcription so you can retry it. You can turn off saving new transcriptions and recordings at any time in Settings → Privacy → Save transcription history; while off, temporary recordings are discarded immediately after transcription (including failed attempts). Recordings never leave your device.",
	"privacy.section7.p2":
		"7.2. Transcribed text and dictionary entries stay on your device until you delete them. When Save transcription history is enabled, Command Mode also saves generated outputs locally in your history (including when insertion falls back to Copy). The Operator holds no copy. If you use Command Mode, any text sent by your chosen local AI CLI to its provider is governed by that provider’s retention policy.",
	"privacy.section7.p3":
		"7.3. We keep analytics and error-tracking events for up to 12 months from the date of receipt.",
	"privacy.section8.title": "8. User rights",
	"privacy.section8.p1":
		"8.1. Because we do not store your audio or transcriptions, delete them directly on your device. Delete one entry on the Home screen to remove that transcription and its recording. To remove every transcription and recording, open Settings → Privacy → Clear History. Wait until any active dictation finishes before you clear history, because if history saving is enabled the app keeps the active recording and saves its transcription when it finishes. If you remove the app alone, local data stays on disk. To remove all local data, delete ~/Library/Application Support/io.voxfusion.app and ~/Library/Logs/io.voxfusion.app on macOS, or %LOCALAPPDATA%\\io.voxfusion.app on Windows.",
	"privacy.section8.p2":
		"8.2. You can request access to, correction of, or deletion of personal data that the Operator processes, and you can withdraw consent at any time. Send requests to hello@voxfusion.io.",
	"privacy.section9.title": "9. Policy changes",
	"privacy.section9.p1":
		"9.1. The Operator can amend this Policy. We publish the current version on this page with the date of the latest update.",
} as const;
