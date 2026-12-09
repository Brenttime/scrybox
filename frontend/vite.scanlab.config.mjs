// Scan Lab build: the app's vite config, but only the scanner harness entry.
import { fileURLToPath } from 'node:url';
import base from './vite.config.js';

export default {
  ...base,
  build: {
    ...base.build,
    outDir: 'dist-scanlab',
    emptyOutDir: true,
    rolldownOptions: { ...base.build.rolldownOptions, input: { scanlab: fileURLToPath(new URL('./scanlab.html', import.meta.url)) } },
  },
};
