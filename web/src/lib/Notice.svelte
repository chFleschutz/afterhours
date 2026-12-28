<script lang="ts">
  import { app } from './app.svelte';
  import { keyOf } from './place';
  import Title from './Title.svelte';

  // What the app answered to the last thing the owner did in this pane, or a question before
  // something that cannot be taken back.
  const notice = $derived(app.notice?.at === keyOf(app.place) ? app.notice : null);
</script>

{#if notice}
  <div class="notice" class:failed={notice.kind !== null && notice.kind !== 'confirm'} role="alert">
    <p><Title text={notice.text} /></p>
    <div class="buttons">
      {#if notice.again}
        <button class="b s" class:y={notice.kind === 'confirm'} onclick={notice.again.does} disabled={app.pending !== null}>{notice.again.label}</button>
      {/if}
      <button class="b s q" onclick={() => (app.notice = null)}>{notice.again ? 'Not now' : 'Close'}</button>
    </div>
  </div>
{/if}

<style>
  .notice {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 6px 16px;
    margin-top: 12px;
    padding: 8px 8px 8px 14px;
    border-radius: 8px;
    background: var(--wash);
  }
  .notice.failed {
    background: var(--badwash);
  }
  p {
    flex: 1 1 260px;
    /* A question may have several lines. */
    white-space: pre-line;
    overflow-wrap: anywhere;
  }
</style>
