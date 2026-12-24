import { resolve } from 'node:path'
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

export default defineConfig({
    root: 'src/renderer',
    clearScreen: false,
    server: { port: 5173, strictPort: true },
    build: { outDir: resolve('out/ui'), emptyOutDir: true, target: 'es2022' },
    resolve: {
        alias: {
            '@renderer': resolve('src/renderer/src'),
            '@components': resolve('src/renderer/src/components')
        }
    },
    plugins: [react(), tailwindcss()]
})
