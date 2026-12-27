import { mount } from 'svelte';
import App from './App.svelte';
import './app.css';
import { app } from './lib/app.svelte';
import { connect } from './lib/core';

const target = document.getElementById('app');
if (!target) throw new Error('the page has no #app element');

mount(App, { target });
app.start(await connect());
