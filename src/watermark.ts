import './app.css';
import WatermarkApp from './lib/components/WatermarkApp.svelte';

const app = new WatermarkApp({
  target: document.getElementById('app')!,
});

export default app;
