import { chromium, test as base } from '@playwright/test'
import { spawn, spawnSync } from 'node:child_process'
import { mkdir, mkdtemp, rm } from 'node:fs/promises'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { crc32, deflateSync } from 'node:zlib'

const executable =
    process.env.APP_PATH ||
    join(process.cwd(), 'src-tauri', 'target', 'release', 'rpuk-screenshot-cropper.exe')
export const cropConfiguration = {
    cropInsets: {
        top: 36,
        right: 0,
        bottom: 53,
        left: 0,
        referenceWidth: 1920,
        referenceHeight: 1080
    },
    cropPresets: {}
}

/** A PNG file of one colour. */
export const png = (width, height, [red, green, blue]) => {
    const chunk = (type, data) => {
        const body = Buffer.concat([Buffer.from(type), data])
        const length = Buffer.alloc(4)
        length.writeUInt32BE(data.length)
        const check = Buffer.alloc(4)
        check.writeUInt32BE(crc32(body))
        return Buffer.concat([length, body, check])
    }
    const header = Buffer.alloc(13)
    header.writeUInt32BE(width, 0)
    header.writeUInt32BE(height, 4)
    header.set([8, 2, 0, 0, 0], 8)
    const row = Buffer.alloc(1 + width * 3)
    for (let x = 0; x < width; x++) row.set([red, green, blue], 1 + x * 3)
    const rows = Buffer.concat(Array(height).fill(row))
    return Buffer.concat([
        Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
        chunk('IHDR', header),
        chunk('IDAT', deflateSync(rows)),
        chunk('IEND', Buffer.alloc(0))
    ])
}

export const dimensions = (file) => ({
    width: file.readUInt32BE(16),
    height: file.readUInt32BE(20)
})

const freePort = () =>
    new Promise((resolve, reject) => {
        const server = createServer()
            .once('error', reject)
            .listen(0, '127.0.0.1', () => {
                const { port } = server.address()
                server.close(() => resolve(port))
            })
    })

/** Starts the built app with its own data folder and connects to its page. */
export const launch = async (data, options = []) => {
    const port = await freePort()
    const child = spawn(executable, [`--user-data-dir=${data}`, ...options], {
        env: {
            ...process.env,
            WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port}`
        },
        stdio: 'ignore'
    })
    const exited = new Promise((resolve) => child.once('exit', resolve))
    let browser
    for (let attempt = 0; !browser; attempt++) {
        try {
            browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`)
        } catch (error) {
            if (attempt > 80 || child.exitCode !== null) {
                child.kill()
                throw error
            }
            await new Promise((resolve) => setTimeout(resolve, 250))
        }
    }
    const context = browser.contexts()[0]
    const page = context.pages()[0] || (await context.waitForEvent('page'))
    await page.waitForFunction(() => Boolean(window.api) && document.readyState === 'complete')
    return {
        page,
        exited,
        child,
        close: async () => {
            await browser.close().catch(() => {})
            // Also ends the WebView2 processes, which would otherwise keep the data folder open.
            if (child.exitCode === null)
                spawnSync('taskkill', ['/pid', String(child.pid), '/T', '/F'], { stdio: 'ignore' })
            await exited
        }
    }
}

/** Gives a test temporary folders, and `start` to open the app with them. */
export const test = base.extend({
    // eslint-disable-next-line no-empty-pattern
    folders: async ({}, provide) => {
        const root = await mkdtemp(join(tmpdir(), 'rpuk-e2e-'))
        const folders = {
            root,
            data: join(root, 'data'),
            source: join(root, 'source'),
            destination: join(root, 'destination')
        }
        await mkdir(folders.source)
        await mkdir(folders.destination)
        await provide(folders)
        await rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 })
    },
    start: async ({ folders }, provide) => {
        const running = []
        await provide(async (...options) => {
            const app = await launch(folders.data, options)
            running.push(app)
            return app
        })
        for (const app of running) await app.close()
    }
})

export const configure = async (page, { source, destination }, changes = {}) => {
    await page.evaluate((settings) => window.api.setSettings(settings), {
        screenshotFolderPath: source,
        destinationFolderPath: destination,
        keepOriginalImage: false,
        gyazoAccessToken: '',
        ...cropConfiguration,
        ...changes
    })
    await page.evaluate(() => window.api.setPreference('walkthroughComplete', true))
    await page.reload()
}
