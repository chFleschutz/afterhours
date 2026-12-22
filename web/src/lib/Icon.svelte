<script lang="ts" module>
  /** Strokes on a 16 by 16 grid. */
  const shapes = {
    check: 'M3.5 8.5l3 3 6-7',
    done: 'M8 1.75a6.25 6.25 0 1 0 0 12.5a6.25 6.25 0 1 0 0-12.5M5.25 8.25l2 2 3.5-4.25',
    needs: 'M8 1.75a6.25 6.25 0 1 0 0 12.5a6.25 6.25 0 1 0 0-12.5M8 4.75v4M8 11.2v.1',
    running: 'M8 1.75a6.25 6.25 0 1 0 0 12.5a6.25 6.25 0 1 0 0-12.5M6.75 5.5v5l4-2.5z',
    review: 'M1.5 8S4 3.5 8 3.5 14.5 8 14.5 8 12 12.5 8 12.5 1.5 8 1.5 8M8 6.250a1.75 1.75 0 1 0 0 3.500a1.75 1.75 0 1 0 0-3.5',
    blocked: 'M4 7.250h8v6.500H4zM5.5 7.250V5a2.5 2.5 0 0 1 5 0v2.25',
    skipped: 'M8 1.75a6.25 6.25 0 1 0 0 12.5a6.25 6.25 0 1 0 0-12.5M5.25 8h5.5',
    reading: 'M8 1.75a6.25 6.25 0 1 0 0 12.5a6.25 6.25 0 1 0 0-12.5M8 4.500V8l2.25 1.5',
    refresh: 'M13.25 8a5.25 5.25 0 1 1-1.5-3.700L13.5 6M13.5 2.500V6H10',
    up: 'M8 13V3.500M4 7.250l4-4 4 4',
    down: 'M8 3v9.500M4 8.750l4 4 4-4',
    away: 'M6.5 3.500h-3v9h9v-3M9 3h4v4M12.75 3.250L7.5 8.5',
  };
  export type IconName = keyof typeof shapes;
</script>

<script lang="ts">
  let { name }: { name: IconName } = $props();
</script>

<svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><path d={shapes[name]} /></svg>

<style>
  svg {
    flex: none;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.6;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
</style>
