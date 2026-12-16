import { blog } from "./ru/blog";
import { common } from "./ru/common";
import { downloads } from "./ru/downloads";
import { faq } from "./ru/faq";
import { features } from "./ru/features";
import { hero } from "./ru/hero";
import { landing } from "./ru/landing";
import { privacy } from "./ru/privacy";
import { security } from "./ru/security";
import { terms } from "./ru/terms";

export const languages = {
	en: "English",
};

export const defaultLang = "en";

export const translations = {
	en: {
		...common,
		...hero,
		...landing,
		...features,
		...faq,
		...downloads,
		...blog,
		...privacy,
		...terms,
		...security,
	},
} as const;

export type TranslationKey = keyof (typeof translations)["en"];
