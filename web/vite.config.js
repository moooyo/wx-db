import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';

function stripLegacyWoff() {
  return {
    name: 'strip-legacy-woff',
    enforce: 'post',
    generateBundle(_options, bundle) {
      for (const [fileName, asset] of Object.entries(bundle)) {
        if (fileName.endsWith('.woff')) {
          delete bundle[fileName];
          continue;
        }
        if (fileName.endsWith('.css') && asset.type === 'asset' && typeof asset.source === 'string') {
          asset.source = asset.source.replace(/,\s*url\([^)]*\.woff(?:\?[^)]*)?\)\s*format\(['"]woff['"]\)/g, '');
        }
      }
    },
  };
}

export default defineConfig({
  plugins: [tailwindcss(), react(), stripLegacyWoff()],
  base: '/',
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    assetsDir: 'ui/assets',
    sourcemap: false,
    target: 'es2022',
    assetsInlineLimit: 0,
  },
  server: {
    proxy: {
      '/api': 'http://127.0.0.1:8787',
      '/blob': 'http://127.0.0.1:8787',
    },
  },
});
