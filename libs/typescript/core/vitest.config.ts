import { defineConfig } from 'vitest/config';

export default defineConfig({
  define: {
    __CUA_VERSION__: JSON.stringify('test'),
  },
});
