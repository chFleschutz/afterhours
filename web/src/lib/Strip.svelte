<script lang="ts">
  import type { IssueRow } from './types/IssueRow';
  import { filled, toneOf } from './words';

  /** A milestone's issues as small cells: green is done, amber waits for the owner. */
  let { issues }: { issues: IssueRow[] } = $props();
  const cells = $derived(filled(issues));
</script>

<span class="strip" class:dense={cells.length > 28} aria-hidden="true">
  {#each cells as issue (issue.number)}<i class={toneOf(issue.status)}></i>{/each}
</span>

<style>
  .strip {
    display: flex;
    gap: 2px;
  }
  .dense {
    gap: 1px;
  }
  i {
    flex: 1;
    max-width: 22px;
    height: 5px;
    border-radius: 1.5px;
    background: var(--cell);
  }
  .hold {
    opacity: 0.5;
  }
  .in {
    background: var(--okfill);
  }
  .ask {
    background: var(--you);
  }
  .fail {
    background: var(--bad);
  }
  .work {
    background: var(--work);
    animation: breathe 2.4s ease-in-out infinite;
  }
  @keyframes breathe {
    50% {
      opacity: 0.45;
    }
  }
</style>
