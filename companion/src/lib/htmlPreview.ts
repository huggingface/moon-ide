// Sandboxed iframes for agent `html preview` fences (ADR 0127).
// Mirrors desktop `src/lib/htmlPreview.ts`: no scripts, no network
// fetches, inline styles and `data:` images only, theme variables
// inherited from the host document.

const POLICY = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:";

const THEME_VARS = [
	'--m-bg',
	'--m-bg-1',
	'--m-bg-2',
	'--m-bg-3',
	'--m-fg',
	'--m-fg-muted',
	'--m-fg-subtle',
	'--m-border',
	'--m-border-strong',
	'--m-accent',
	'--m-accent-strong',
	'--m-accent-tint',
	'--m-danger',
	'--m-success',
	'--m-warning',
	'--m-font-ui',
	'--m-font-mono',
	'--m-radius-sm',
	'--m-radius-md',
	'--m-radius-lg',
	'--m-space-1',
	'--m-space-2',
	'--m-space-3',
	'--m-space-4',
	'--m-text-xs',
	'--m-text-sm',
	'--m-text-md',
	'--m-text-lg',
];

export function previewDocument(html: string, theme: Record<string, string>, scheme = 'normal'): string {
	const vars = Object.entries(theme)
		.filter(([, value]) => value !== '')
		.map(([name, value]) => `${name}: ${value};`)
		.join(' ');
	return (
		`<!doctype html><html><head><meta charset="utf-8">` +
		`<meta http-equiv="Content-Security-Policy" content="${POLICY}">` +
		`<style>:root { ${vars} color-scheme: ${scheme}; } ` +
		`html, body { margin: 0; background: var(--m-bg); color: var(--m-fg); ` +
		`font-family: var(--m-font-ui, sans-serif); font-size: var(--m-text-md, 13px); line-height: 1.45; } ` +
		`body { padding: 8px; overflow: hidden; } a { color: var(--m-accent); } ` +
		`*, *::before, *::after { box-sizing: border-box; }</style>` +
		`</head><body>${html}</body></html>`
	);
}

export function decodePreview(encoded: string): string {
	try {
		return new TextDecoder().decode(Uint8Array.from(atob(encoded), (char) => char.charCodeAt(0)));
	} catch {
		return '';
	}
}

function currentTheme(): Record<string, string> {
	const style = getComputedStyle(document.documentElement);
	return Object.fromEntries(THEME_VARS.map((name) => [name, style.getPropertyValue(name).trim()]));
}

export function mountHtmlPreviews(root: HTMLElement, onLink: (href: string) => void): void {
	const slots = root.querySelectorAll<HTMLElement>('.md-html-preview:not([data-mounted])');
	if (slots.length === 0) {
		return;
	}
	const theme = currentTheme();
	const scheme = getComputedStyle(document.documentElement).colorScheme || 'normal';
	for (const slot of slots) {
		slot.dataset.mounted = 'true';
		const frame = document.createElement('iframe');
		frame.setAttribute('sandbox', 'allow-same-origin');
		frame.setAttribute('referrerpolicy', 'no-referrer');
		frame.title = 'Preview drawn by the agent';
		frame.srcdoc = previewDocument(decodePreview(slot.dataset.html ?? ''), theme, scheme);
		frame.addEventListener('load', () => wireFrame(frame, onLink));
		slot.replaceChildren(frame);
	}
}

function linkAt(target: EventTarget | null): { href: string | null } | null {
	if (target === null) {
		return null;
	}
	const closest: unknown = Reflect.get(target, 'closest');
	if (typeof closest !== 'function') {
		return null;
	}
	const anchor: unknown = Reflect.apply(closest, target, ['a']);
	if (anchor === null || typeof anchor !== 'object') {
		return null;
	}
	const href: unknown = Reflect.apply(Reflect.get(anchor, 'getAttribute'), anchor, ['href']);
	return { href: typeof href === 'string' ? href : null };
}

function wireFrame(frame: HTMLIFrameElement, onLink: (href: string) => void): void {
	const doc = frame.contentDocument;
	if (doc === null) {
		return;
	}
	const fit = () => {
		frame.style.height = `${Math.ceil(doc.documentElement.scrollHeight)}px`;
	};
	fit();
	for (const anchor of doc.querySelectorAll('a[href]')) {
		anchor.setAttribute('target', '_blank');
	}
	new ResizeObserver(fit).observe(doc.body);
	doc.addEventListener('click', (event) => {
		const anchor = linkAt(event.target);
		if (anchor === null) {
			return;
		}
		event.preventDefault();
		const href = anchor.href;
		if (href !== null && href !== '' && !href.startsWith('#')) {
			onLink(href);
		}
	});
}
