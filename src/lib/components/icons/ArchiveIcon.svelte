<script lang="ts">
	// Archive-box glyph for tucking finished sessions out of the
	// active list without deleting them.

	type Props = { size?: number };
	let { size = 14 }: Props = $props();
</script>

<svg
	xmlns="http://www.w3.org/2000/svg"
	width={size}
	height={size}
	viewBox="0 0 16 16"
	fill="none"
	stroke="currentColor"
	stroke-width="1.4"
	stroke-linecap="round"
	stroke-linejoin="round"
	aria-hidden="true"
	focusable="false"
>
	<rect x="2" y="2.5" width="12" height="3" rx="0.8" />
	<path d="M3.2 5.5v7a1 1 0 0 0 1 1h7.6a1 1 0 0 0 1-1v-7" />
	<path d="M6.2 8.8h3.6" />
</svg>
