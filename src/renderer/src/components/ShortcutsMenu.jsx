import { useEffect, useRef, useState } from 'react'
import { Keyboard } from 'lucide-react'
import { KEYBOARD_SHORTCUTS } from '@renderer/lib/keyboardShortcuts'

const ShortcutsMenu = () => {
    const [open, setOpen] = useState(false)
    const buttonRef = useRef(null)

    useEffect(() => {
        if (!open) return undefined
        const handleKeyDown = (event) => {
            if (event.key !== 'Escape') return
            setOpen(false)
            buttonRef.current?.focus()
        }
        window.addEventListener('keydown', handleKeyDown)
        return () => window.removeEventListener('keydown', handleKeyDown)
    }, [open])

    return (
        <div className="relative">
            <button
                ref={buttonRef}
                aria-label="Keyboard shortcuts"
                title="Keyboard shortcuts"
                aria-haspopup="dialog"
                aria-expanded={open}
                onClick={() => setOpen((value) => !value)}
                className="grid size-9 place-items-center rounded-lg bg-[#202227] text-white/80 transition hover:bg-[#292c32] hover:text-white"
            >
                <Keyboard size={17} />
            </button>
            {open && (
                <>
                    <div
                        data-testid="shortcuts-backdrop"
                        className="fixed inset-x-0 bottom-0 top-8 z-40"
                        onClick={() => setOpen(false)}
                    />
                    <div
                        role="dialog"
                        aria-label="Keyboard shortcuts"
                        className="absolute right-0 top-11 z-50 max-h-[calc(100vh-104px)] w-[290px] overflow-y-auto rounded-lg border border-white/10 bg-[#17191d] px-4 pb-3 pt-1 shadow-2xl"
                    >
                        {KEYBOARD_SHORTCUTS.map(({ title, shortcuts }) => (
                            <section key={title} className="mt-3">
                                <h3 className="mb-1 text-[11px] font-semibold text-white/45">
                                    {title}
                                </h3>
                                <ul>
                                    {shortcuts.map(({ keys, action }) => (
                                        <li
                                            key={`${action}${keys}`}
                                            className="flex min-h-7 items-center justify-between gap-3 text-xs"
                                        >
                                            <span className="text-white/75">{action}</span>
                                            <span className="flex flex-col items-end gap-1 py-0.5">
                                                {keys.map((combination) => (
                                                    <span
                                                        key={combination.join()}
                                                        className="flex gap-1"
                                                    >
                                                        {combination.map((key) => (
                                                            <kbd
                                                                key={key}
                                                                className="rounded border border-white/10 bg-[#292c32] px-1.5 py-0.5 font-[inherit] text-[10px] font-semibold text-white/80"
                                                            >
                                                                {key}
                                                            </kbd>
                                                        ))}
                                                    </span>
                                                ))}
                                            </span>
                                        </li>
                                    ))}
                                </ul>
                            </section>
                        ))}
                    </div>
                </>
            )}
        </div>
    )
}

export default ShortcutsMenu
