<script lang="ts">
  import { app } from './app.svelte';
  import { when } from './format';
  import { resting, turnPlaces } from './place';
  import type { AppState } from './types/AppState';

  let { state }: { state: AppState } = $props();

  const working = $derived(state.working.length);
  const turns = $derived(turnPlaces(state).length);
  const limited = $derived(state.claude.limited_until !== null && state.claude.limited_until > app.now ? state.claude.limited_until : null);
  /** Until a project was read nobody knows whether something waits in it. */
  const reading = $derived(state.projects.some((project) => project.read_at === null && project.problems.length === 0));
  const paused = $derived(state.projects.find((project) => project.activity === 'paused'));
  const rests = $derived(resting(state));
</script>

<main>
  <button class="b s back" onclick={() => app.back()}>Back to the list</button>
  <div class="hello">
    {#if turns > 0}
      <h1>{turns === 1 ? 'One thing waits for you' : `${turns} things wait for you`}</h1>
      <button class="b y" onclick={() => app.first()}>Show {turns === 1 ? 'it' : 'the first'}</button>
    {:else if reading}
      <h1>Looking for what waits</h1>
    {:else}
      <h1>Nothing needs you</h1>
    {/if}
    {#if limited !== null}
      <p>Claude's limit is reached.<br />The work goes on by itself at {when(limited, app.now)}.</p>
    {:else if working > 0}
      <p>{working === 1 ? 'One session is' : `${working} sessions are`} at work.<br />You can close the window, the work goes on.</p>
    {:else if turns === 0 && reading}
      <p>Reading your projects from GitHub…</p>
    {:else if turns === 0 && paused}
      <p>{paused.name} is paused.<br />Press Resume in the list and its work goes on.</p>
    {:else if turns === 0 && rests}
      <p>{rests.name} is on, but nothing of it can go on right now.</p>
      <button class="b" onclick={() => app.go(rests.place)}>Show why</button>
    {:else if turns === 0}
      <p>Nothing runs either.<br />Choose a milestone and press Run.</p>
    {/if}
  </div>
</main>

<style>
  main {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    border: solid var(--line);
    border-width: 1px 0 0 1px;
    border-top-left-radius: 10px;
    background: var(--sheet);
  }
  .back {
    display: none;
    margin: 12px 16px 0;
  }
  .hello {
    flex: 1;
    align-self: stretch;
    display: grid;
    place-content: center;
    justify-items: center;
    gap: 14px;
    padding: 24px;
    text-align: center;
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
  @media (max-width: 820px) {
    main {
      border-width: 0;
      border-radius: 0;
    }
    .back {
      display: inline-flex;
    }
  }
</style>
