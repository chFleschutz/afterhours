<script lang="ts">
  import { app } from './app.svelte';
</script>

<main>
  <!-- The app's icon. Its moon is not amber here: nothing waits yet. -->
  <svg width="60" height="60" viewBox="190 200 660 660" aria-hidden="true">
    <path d="M458 206A330 330 0 1 0 834 632 290 290 0 0 1 458 206z" />
    <rect x="640" y="300" width="180" height="180" rx="40" />
  </svg>
  <h1>Open a project folder</h1>
  <p>Any folder with a GitHub repository.<br />There is nothing to set up.</p>
  <button class="b p" onclick={() => app.openFolder()}>Open folder <kbd>Ctrl O</kbd></button>
  <p class="or">or run <code>afterhours .</code> in it, or drop it here</p>
</main>

<style>
  main {
    height: 100%;
    display: grid;
    place-content: center;
    justify-items: center;
    gap: 14px;
    padding: 24px;
    border-top: 1px solid var(--line);
    background: var(--sheet);
    text-align: center;
  }
  svg {
    margin-bottom: 6px;
  }
  path {
    fill: var(--ink3);
  }
  rect {
    fill: var(--work);
  }
  h1 {
    font-size: 28px;
    line-height: 36px;
  }
  p {
    max-width: 44ch;
    color: var(--ink2);
    font-size: 14px;
    text-wrap: balance;
  }
  .or {
    color: var(--ink3);
    font-size: 13px;
  }
</style>
