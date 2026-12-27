<script lang="ts" module>
  /** What a mark stands for. `ring` is a session at work, with its step as `k`. */
  export type Mark = 'question' | 'failed' | 'look' | 'merge' | 'paused' | 'problem' | 'kept' | 'next' | 'idle' | 'hold' | 'in' | 'ring';

  /** The three thirds of a ring: implement, review, CI. */
  const ARCS = [0, 1, 2].map((third) => {
    const point = (degrees: number) => {
      const angle = (degrees * Math.PI) / 180;
      return `${(8 + 6 * Math.cos(angle)).toFixed(2)} ${(8 + 6 * Math.sin(angle)).toFixed(2)}`;
    };
    return `M${point(third * 120 - 81)}A6 6 0 0 1 ${point(third * 120 + 21)}`;
  });
</script>

<script lang="ts">
  let { mark, k = 0 }: { mark: Mark; k?: number } = $props();
</script>

<svg width="16" height="16" viewBox="0 0 16 16" class={mark} aria-hidden="true">
  {#if mark === 'ring'}
    {#each ARCS as arc, third (third)}
      <path d={arc} class:was={third < k} class:is={third === k} />
    {/each}
  {:else if mark === 'question'}
    <circle cx="8" cy="8" r="7" class="disc" />
    <path d="M6.1 6.4a1.95 1.95 0 1 1 2.7 1.8c-.6.26-.8.6-.8 1.1M8 11.5v.1" />
  {:else if mark === 'failed'}
    <circle cx="8" cy="8" r="7" class="disc" />
    <path d="M8 4.6v4M8 11.2v.1" />
  {:else if mark === 'look'}
    <path d="M1.6 8S4 3.6 8 3.6 14.4 8 14.4 8 12 12.4 8 12.4 1.6 8 1.6 8z" />
    <circle cx="8" cy="8" r="1.7" />
  {:else if mark === 'merge'}
    <circle cx="4.500" cy="4" r="1.8" />
    <circle cx="4.500" cy="12" r="1.8" />
    <circle cx="11.500" cy="12" r="1.8" />
    <path d="M4.5 6v4M11.5 10V6.500a2 2 0 0 0-2-2H8" />
  {:else if mark === 'paused'}
    <circle cx="8" cy="8" r="6.2" />
    <path d="M6.4 5.800v4.400M9.600 5.800v4.400" />
  {:else if mark === 'problem'}
    <path d="M8 2.200l6.200 11.300H1.800zM8 6.600v3M8 11.500v.1" />
  {:else if mark === 'kept'}
    <path d="M1.800 12.800V3.600h4.400l1.500 1.700h6.500v7.500z" />
  {:else if mark === 'in'}
    <path d="M4 8.400l2.600 2.600L12 5.400" />
  {:else if mark === 'hold'}
    <path d="M4.500 8h7" />
  {:else}
    <circle cx="8" cy="8" r="6" />
  {/if}
</svg>

<style>
  svg {
    flex: none;
    fill: none;
    stroke: var(--ink3);
    stroke-width: 1.3;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .disc {
    stroke: none;
  }
  .question {
    stroke: var(--youink);
    stroke-width: 1.5;
  }
  .question .disc {
    fill: var(--you);
  }
  .failed {
    stroke: light-dark(#fff, #2b0905);
    stroke-width: 1.7;
  }
  .failed .disc {
    fill: var(--bad);
  }
  .look,
  .merge,
  .paused,
  .problem,
  .kept {
    stroke: var(--youtext);
    stroke-width: 1.5;
  }
  .next {
    stroke-dasharray: 2 2.4;
  }
  .in {
    stroke: var(--ok);
    stroke-width: 1.7;
  }
  .ring path {
    stroke: var(--cell);
    stroke-width: 2;
  }
  .ring .was {
    stroke: var(--work);
    opacity: 0.55;
  }
  .ring .is {
    stroke: var(--work);
    stroke-width: 3;
    animation: breathe 2.4s ease-in-out infinite;
  }
  @keyframes breathe {
    50% {
      opacity: 0.5;
    }
  }
</style>
