import test from "node:test";
import assert from "node:assert/strict";
import { getImageViewerAction } from "../src/renderer/src/lib/imageViewerShortcuts.js";

test("maps image viewer navigation keys", () => {
    assert.equal(getImageViewerAction({ key: "ArrowLeft", ctrlKey: false }), "previous");
    assert.equal(getImageViewerAction({ key: "ArrowRight", ctrlKey: false }), "next");
});

test("maps Space to image selection", () => {
    assert.equal(getImageViewerAction({ key: " ", ctrlKey: false }), "select");
});

test("maps Ctrl+C regardless of C casing", () => {
    assert.equal(getImageViewerAction({ key: "c", ctrlKey: true }), "copy");
    assert.equal(getImageViewerAction({ key: "C", ctrlKey: true }), "copy");
});

test("maps Ctrl+0 to the normal zoom", () => {
    assert.equal(getImageViewerAction({ key: "0", ctrlKey: true }), "reset-zoom");
    assert.equal(getImageViewerAction({ key: "0", ctrlKey: false }), null);
});

test("maps Escape to close and ignores unrelated keys", () => {
    assert.equal(getImageViewerAction({ key: "Escape", ctrlKey: false }), "close");
    assert.equal(getImageViewerAction({ key: "Enter", ctrlKey: false }), null);
});
