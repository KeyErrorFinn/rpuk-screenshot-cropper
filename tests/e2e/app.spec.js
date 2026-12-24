import { expect } from '@playwright/test'
import { createServer } from 'node:http'
import {
    access,
    copyFile,
    mkdir,
    readFile,
    readdir,
    rename,
    stat,
    writeFile
} from 'node:fs/promises'
import { join } from 'node:path'
import { configure, cropConfiguration, dimensions, png, test } from './helpers.js'

const exists = (path) =>
    access(path).then(
        () => true,
        () => false
    )
const dateFolder = (date) =>
    [date.getDate(), date.getMonth() + 1, date.getFullYear() % 100]
        .map((part) => String(part).padStart(2, '0'))
        .join('-')

test('the page has its bridge and nothing more, and crops from the interface', async ({
    folders,
    start
}) => {
    const { page } = await start()
    await expect(page).toHaveTitle(/RPUK Screenshot Cropper/i)
    const bridge = await page.evaluate(async () => ({
        hasNode: Boolean(window.process),
        settings: await window.api.getSettings(),
        version: await window.api.getAppVersion()
    }))
    expect(bridge).toEqual({
        hasNode: false,
        settings: undefined,
        version: JSON.parse(await readFile('package.json', 'utf8')).version
    })
    await expect(page.getByText('Set up RPUK Cropper')).toBeVisible()
    await writeFile(join(folders.source, 'smoke.png'), png(1920, 1080, [51, 102, 153]))
    await configure(page, folders)
    await expect(page.getByText('Incoming screenshots')).toBeVisible()
    await page.getByRole('checkbox').first().click()
    await page.getByRole('button', { name: 'Crop selected' }).click()
    await expect.poll(() => exists(join(folders.source, 'smoke.png'))).toBe(false)
    const [date] = await readdir(join(folders.destination, 'cropped'))
    expect(
        dimensions(await readFile(join(folders.destination, 'cropped', date, 'cropped_smoke.png')))
    ).toEqual({ width: 1920, height: 991 })
})

test('results have the same types as before', async ({ folders, start }) => {
    const { page } = await start()
    await writeFile(join(folders.source, 'a.png'), png(1920, 1080, [1, 2, 3]))
    await configure(page, folders)
    const result = await page.evaluate(async ({ source }) => {
        const [image] = await window.api.getScreenshots(source)
        const thumbnail = await window.api.getSourceThumbnail(source, 'a.png')
        const file = await window.api.getSourceImage(source, 'a.png')
        const refused = await window.api
            .getSourceImage(source, '../config.json')
            .catch((error) => error instanceof Error && error.message)
        const elsewhere = await window.api
            .getScreenshots('C:\\Windows')
            .catch((error) => error.message)
        return {
            date: image.modified instanceof Date,
            size: [image.width, image.height],
            thumbnail:
                thumbnail instanceof Uint8Array && String.fromCharCode(...thumbnail.slice(8, 12)),
            file: file.length,
            refused,
            elsewhere,
            missing: (await window.api.getPreference('activityHistory')) === undefined,
            pending: await window.api.getPendingUpload()
        }
    }, folders)
    expect(result).toMatchObject({
        date: true,
        size: [1920, 1080],
        thumbnail: 'WEBP',
        refused: 'Invalid path segment',
        elsewhere: 'Screenshot folder does not match the configured folder',
        pending: null
    })
    expect(result.file).toBe((await stat(join(folders.source, 'a.png'))).size)
})

test('a new screenshot appears without reloading, and a damaged one gives a message', async ({
    folders,
    start
}) => {
    const { page } = await start()
    await configure(page, folders)
    await expect(page.getByText('No screenshots found')).toBeVisible()
    await writeFile(join(folders.source, 'watched.png'), png(1280, 720, [34, 68, 102]))
    await expect(page.getByRole('checkbox')).toHaveCount(1)
    await writeFile(join(folders.source, 'broken.png'), 'not an image')
    await expect(page.getByText('Could not load broken.png')).toBeVisible()
})

test('cropping never overwrites a file, and the batch can be restored', async ({
    folders,
    start
}) => {
    const { page } = await start()
    await configure(page, folders)
    const original = png(1920, 1080, [85, 119, 153])
    const sourceFile = join(folders.source, 'collision.png')
    await writeFile(sourceFile, original)
    const outputFolder = join(
        folders.destination,
        'cropped',
        dateFolder((await stat(sourceFile)).mtime)
    )
    await mkdir(outputFolder, { recursive: true })
    await writeFile(join(outputFolder, 'cropped_collision.png'), 'existing-output')
    const result = await page.evaluate(
        ({ source, destination, configuration }) =>
            window.api.cropScreenshots(
                source,
                destination,
                false,
                ['collision.png'],
                configuration
            ),
        { ...folders, configuration: cropConfiguration }
    )
    expect(result.success).toBe(true)
    expect(result.croppedImages[0].name).toBe('cropped_collision (2).png')
    expect(await readFile(join(outputFolder, 'cropped_collision.png'), 'utf8')).toBe(
        'existing-output'
    )
    expect(await exists(sourceFile)).toBe(false)
    expect((await page.evaluate(() => window.api.undoLastCrop())).success).toBe(true)
    expect((await readFile(sourceFile)).equals(original)).toBe(true)
    expect(await readdir(outputFolder)).toEqual(['cropped_collision.png'])
})

test('files dropped on the window are imported', async ({ folders, start }) => {
    const { page } = await start()
    await configure(page, folders)
    await expect(page.getByText('No screenshots found')).toBeVisible()
    const dropped = join(folders.root, 'dropped.png')
    await writeFile(dropped, png(800, 600, [9, 99, 9]))
    // What Tauri sends when Windows reports a drop. Dragging from Explorer itself cannot be automated here.
    const drag = (event, payload) =>
        page.evaluate(
            ({ event, payload }) => {
                const listeners = window.__TAURI_INTERNALS__
                return listeners
                    .invoke('plugin:event|emit', { event, payload })
                    .catch((error) => String(error))
            },
            { event, payload }
        )
    // The page itself is not allowed to send events.
    expect(
        await drag('tauri://drag-enter', { paths: [dropped], position: { x: 400, y: 300 } })
    ).toMatch(/not allowed/)
    const imported = await page.evaluate(
        (path) => window.api.importImageFiles([{ path, name: 'dropped.png' }]),
        dropped
    )
    expect(imported).toEqual({ imported: [{ name: 'dropped.png' }], failed: [] })
    await expect(page.getByRole('checkbox')).toHaveCount(1)
})

test('uploads go to Gyazo with the saved token, and only once', async ({ folders, start }) => {
    const requests = []
    const server = createServer((request, response) => {
        const chunks = []
        request
            .on('data', (chunk) => chunks.push(chunk))
            .on('end', () => {
                // Without an image address the app has no link to copy, so whoever runs the tests keeps their clipboard.
                requests.push({
                    authorization: request.headers.authorization,
                    body: Buffer.concat(chunks).toString('latin1')
                })
                response.end(JSON.stringify({ permalink_url: 'https://gyazo.com/abc' }))
            })
    })
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    try {
        const cropped = join(folders.destination, 'cropped', '14-09-26')
        await mkdir(cropped, { recursive: true })
        await writeFile(join(cropped, 'cropped_a.png'), png(100, 100, [7, 7, 7]))
        const { page } = await start(
            `--gyazo-endpoint=http://127.0.0.1:${server.address().port}/api/upload`
        )
        await configure(page, folders, { gyazoAccessToken: 'fake-token' })
        const upload = () =>
            page.evaluate(async ({ destination }) => {
                const { gyazoAccessToken } = await window.api.getSettings()
                return window.api.uploadToGyazo(destination, gyazoAccessToken, [
                    { folder: '14-09-26', name: 'cropped_a.png' }
                ])
            }, folders)
        expect((await upload()).uploaded[0]).toMatchObject({
            ok: true,
            filename: 'cropped_a.png',
            permalink_url: 'https://gyazo.com/abc'
        })
        expect(await upload()).toMatchObject({ uploaded: [], failed: [], skipped: 1 })
        expect(requests).toHaveLength(1)
        expect(requests[0].authorization).toBe('Bearer fake-token')
        const [folder] = await page.evaluate(
            ({ destination }) => window.api.getCroppedFolders(destination),
            folders
        )
        expect(folder).toMatchObject({ folderName: '14-09-26', imageCount: 1, uploadedCount: 1 })
        const saved = await readFile(join(folders.data, 'config.json'), 'utf8')
        expect(saved).toContain('https://gyazo.com/abc')
        expect(saved).not.toContain('fake-token')
    } finally {
        server.closeAllConnections()
        server.close()
    }
})

test('data from the Electron version is brought along and its last crop can be undone', async ({
    folders,
    start
}) => {
    const root = join(folders.root, 'rpuk-screenshot-cropper')
    // Where 2.0.2 kept its data: moving Chromium's cache moved Electron's data folder with it.
    const old = join(root, 'ChromiumCache-v2', 'rpuk-screenshot-cropper')
    const backup = join(old, 'crop-undo', '1-abc', 'shot.png')
    await mkdir(join(old, 'crop-undo', '1-abc'), { recursive: true })
    await writeFile(backup, png(64, 64, [1, 1, 1]))
    const cropped = join(folders.destination, 'cropped', '14-09-26')
    await mkdir(cropped, { recursive: true })
    await copyFile(backup, join(cropped, 'cropped_shot.png'))
    const config = JSON.stringify({
        settings: {
            screenshotFolderPath: folders.source,
            destinationFolderPath: folders.destination,
            keepOriginalImage: true,
            gyazoAccessTokenEncrypted: 'djEwbm90IHJlYWRhYmxl',
            ...cropConfiguration
        },
        walkthroughComplete: true,
        cropBatches: [
            {
                id: '1-abc',
                createdAt: '2026-09-14T10:00:00.000Z',
                status: 'complete',
                errors: [],
                items: [
                    {
                        filename: 'shot.png',
                        sourcePath: join(folders.source, 'shot.png'),
                        backupPath: backup,
                        folder: '14-09-26',
                        outputs: [],
                        committedOutputs: [join(cropped, 'cropped_shot.png')]
                    }
                ]
            }
        ]
    })
    await writeFile(join(old, 'config.json'), config)
    const { page } = await start(`--legacy-data-dir=${root}`)
    await expect(page.getByText('Incoming screenshots')).toBeVisible()
    await expect(page.getByText(/token could not be carried over/)).toBeVisible()
    expect(await readFile(join(old, 'config.json'), 'utf8')).toBe(config)
    await rename(root, `${root}-gone`)
    expect((await page.evaluate(() => window.api.getSettings())).keepOriginalImage).toBe(true)
    expect((await page.evaluate(() => window.api.undoCropBatch('1-abc'))).success).toBe(true)
    expect(await exists(join(folders.source, 'shot.png'))).toBe(true)
})

test('the shortcuts are listed, and work', async ({ folders, start }) => {
    await writeFile(join(folders.source, 'a.png'), png(1920, 1080, [51, 102, 153]))
    const { page, exited } = await start()
    await configure(page, folders)
    await page.getByRole('button', { name: 'Keyboard shortcuts' }).click()
    await expect(page.getByRole('dialog', { name: 'Keyboard shortcuts' })).toContainText(
        'Minimize to taskbar'
    )
    await page.keyboard.press('Escape')
    await expect(page.getByRole('dialog', { name: 'Keyboard shortcuts' })).toBeHidden()

    const width = await page.evaluate(() => innerWidth)
    await page.keyboard.press('F11')
    await expect
        .poll(() =>
            page.evaluate(() => innerWidth === screen.width && innerHeight === screen.height)
        )
        .toBe(true)
    await page.keyboard.press('F11')
    await expect.poll(() => page.evaluate(() => innerWidth)).toBe(width)

    await page.getByTitle('Open enlarged viewer').click()
    await page.getByRole('button', { name: 'Zoom in' }).click()
    await expect(page.getByText('1.25×')).toBeVisible()
    await page.keyboard.press('Control+0')
    await expect(page.getByText('1×', { exact: true })).toBeVisible()
    await page.keyboard.press('Escape')

    await page.getByRole('button', { name: 'Open settings' }).click()
    await page.getByRole('button', { name: 'Edit crop area' }).click()
    await page.getByRole('button', { name: 'Zoom in' }).click()
    await expect(page.getByText('1.25×')).toBeVisible()
    await page.keyboard.press('Control+0')
    await expect(page.getByText('1×', { exact: true })).toBeVisible()

    await page.keyboard.press('Control+W').catch(() => {})
    expect(
        await Promise.race([
            exited,
            new Promise((resolve) => setTimeout(resolve, 10_000, 'still running'))
        ])
    ).toBe(0)
})

test('closing the window ends the app', async ({ start }) => {
    const { page, exited } = await start()
    await page.evaluate(() => window.api.close())
    expect(
        await Promise.race([
            exited,
            new Promise((resolve) => setTimeout(resolve, 10_000, 'still running'))
        ])
    ).toBe(0)
})
