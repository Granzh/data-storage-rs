"use strict";

const form = document.getElementById("upload-form");
const fileInput = document.getElementById("upload-file");
const submit = document.getElementById("upload-submit");
const reset = document.getElementById("upload-reset");
const progress = document.getElementById("upload-progress");
const status = document.getElementById("upload-status");
const csrf = form.elements.namedItem("csrf").value;
const shareList = document.getElementById("share-list");
const shareStatus = document.getElementById("share-status");
let attempt;

fileInput.disabled = false;
submit.disabled = false;

function clearAttempt() {
    attempt = undefined;
    progress.value = 0;
    status.textContent = "";
    submit.textContent = "Upload";
    submit.disabled = false;
    reset.hidden = true;
}

fileInput.addEventListener("change", clearAttempt);
reset.addEventListener("click", clearAttempt);

async function post(path, headers = {}, body) {
    const response = await fetch(path, {
        method: "POST",
        headers: { "X-CSRF-Token": csrf, ...headers },
        body,
    });
    const result = await response.json().catch(() => ({}));
    if (!response.ok) {
        const error = new Error(result.error || `Request failed (${response.status}).`);
        error.status = response.status;
        throw error;
    }
    return result;
}

function putFile(target, file) {
    return new Promise((resolve, reject) => {
        const xhr = new XMLHttpRequest();
        xhr.open("PUT", target.url);
        for (const [name, value] of Object.entries(target.headers)) {
            xhr.setRequestHeader(name, value);
        }
        xhr.upload.onprogress = (event) => {
            if (event.lengthComputable && event.total > 0) {
                progress.value = 100 * event.loaded / event.total;
            } else {
                progress.removeAttribute("value");
            }
        };
        xhr.onload = () => {
            if (xhr.status >= 200 && xhr.status < 300) {
                resolve();
            } else {
                reject(new Error(`Storage rejected the upload (${xhr.status}).`));
            }
        };
        xhr.onerror = () => reject(new Error("Could not confirm the upload with storage."));
        xhr.send(file);
    });
}

function showShare(file, name) {
    const row = document.createElement("li");
    row.dataset.fileId = file.id;
    const label = document.createElement("strong");
    label.textContent = name;
    row.append(label);
    if (file.share_active) {
        const actions = document.createElement("div");
        const link = document.createElement("a");
        link.href = file.share_url;
        link.rel = "noreferrer";
        link.textContent = "Open share link";
        actions.append(link);
        for (const [action, text] of [["copy", "Copy link"], ["revoke", "Revoke link"]]) {
            const button = document.createElement("button");
            button.type = "button";
            button.className = "secondary";
            button.dataset.shareAction = action;
            button.textContent = text;
            actions.append(" ", button);
        }
        row.append(actions);
    } else {
        const message = document.createElement("p");
        message.textContent = "Link revoked";
        row.append(message);
    }
    const previous = Array.from(shareList.children).find((item) => item.dataset.fileId === file.id);
    if (previous) previous.replaceWith(row);
    else shareList.prepend(row);
}

shareList.addEventListener("click", async (event) => {
    const button = event.target.closest("button[data-share-action]");
    if (!button || button.disabled) return;
    const row = button.closest("li[data-file-id]");
    if (button.dataset.shareAction === "copy") {
        try {
            await navigator.clipboard.writeText(row.querySelector("a").href);
            shareStatus.textContent = "Link copied.";
        } catch {
            shareStatus.textContent = "Could not copy automatically. Copy the address from the share link.";
        }
        return;
    }
    if (!confirm("Revoke this link? Anyone using it will lose access.")) return;
    button.disabled = true;
    try {
        const id = row.dataset.fileId;
        await post(`/api/uploads/${id}/revoke`);
        showShare({ id, share_active: false }, row.querySelector("strong").textContent);
        shareStatus.textContent = "Link revoked.";
    } catch (error) {
        button.disabled = false;
        shareStatus.textContent = error.message;
    }
});

form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const file = fileInput.files[0];
    if (!file || submit.disabled) return;
    attempt ??= { key: crypto.randomUUID(), id: null, transfer: "unsent" };
    submit.disabled = fileInput.disabled = reset.disabled = true;
    let finished = false;
    try {
        let putError;
        if (attempt.transfer === "unsent") {
            status.textContent = "Preparing upload…";
            const created = await post("/api/uploads", {
                "Content-Type": "application/json",
                "Idempotency-Key": attempt.key,
            }, JSON.stringify({ filename: file.name, size: file.size }));
            attempt.id = created.id;
            if (created.status === "ready") {
                attempt.transfer = "sent";
            } else if (!created.put) {
                throw new Error("This upload no longer accepts bytes. Start over to try again.");
            } else {
                progress.value = 0;
                status.textContent = "Sending file to storage…";
                try {
                    await putFile(created.put, file);
                    attempt.transfer = "sent";
                } catch (error) {
                    // The PUT might have committed despite a lost response or
                    // a create-only conflict. Check before trying to send again.
                    attempt.transfer = "uncertain";
                    putError = error;
                }
            }
        }
        status.textContent = "Verifying upload…";
        const completed = await post(`/api/uploads/${attempt.id}/complete`).catch((error) => {
            if (attempt.transfer === "uncertain" && error.status === 409) {
                attempt.transfer = "unsent";
                if (putError) throw putError;
            }
            throw error;
        });
        progress.value = 100;
        showShare(completed, file.name);
        status.textContent = "Upload complete. The link is listed under Your files.";
        finished = true;
    } catch (error) {
        if (!progress.hasAttribute("value")) progress.value = 0;
        status.textContent = error.message;
        submit.textContent = attempt.transfer === "unsent" ? "Retry upload" : "Retry completion";
    } finally {
        fileInput.disabled = reset.disabled = false;
        reset.hidden = false;
        submit.disabled = finished;
    }
});
