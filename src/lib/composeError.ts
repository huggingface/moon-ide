/** Status words docker compose prints on its progress lines. */
const PROGRESS = new Set([
	'creating',
	'created',
	'starting',
	'started',
	'running',
	'waiting',
	'healthy',
	'stopping',
	'stopped',
	'removing',
	'removed',
	'recreate',
	'recreated',
	'restarting',
	'pulling',
	'pulled',
	'building',
	'built',
	'exited',
	'skipped',
]);

/** Splits a compose failure into the lines that say what went wrong and
 * the full output. docker compose writes its progress ("Container x
 * Started", "[+] Running 5/7") to stderr too, so a failure arrives
 * buried in it. */
export function composeErrorLines(error: string): { problems: string[]; full: string } {
	const lines = error.split('\n');
	const problems = lines
		.map((line) => line.replace(/^docker compose failed \(exit \d+\):\s*/, '').trim())
		.filter((line) => line !== '' && !isProgress(line));
	return { problems: problems.length > 0 ? problems : [error.trim()], full: error.trim() };
}

function isProgress(line: string): boolean {
	if (line.startsWith('[+]')) {
		return true;
	}
	const words = line.split(/\s+/);
	const last = words.at(-1)?.toLowerCase() ?? '';
	if (/^(Container|Network|Volume|Image)$/.test(words[0] ?? '') && PROGRESS.has(last)) {
		return true;
	}
	// `<service> Pulling` / `<layer> Pull complete` and the like.
	return (
		words.length <= 3 &&
		(PROGRESS.has(last) || /^(pull complete|download complete|already exists)$/i.test(words.slice(-2).join(' ')))
	);
}
