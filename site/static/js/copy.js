for (const pre of document.querySelectorAll('.command pre, pre:has(> code[data-lang="sh"])')) {
  const code = pre.querySelector("code");
  const button = document.createElement("button");
  const note = document.createElement("span");
  let timer;
  const show = (label, message, className) => {
    button.textContent = label;
    button.setAttribute("aria-label", `${label} command`);
    note.className = className;
    note.textContent = message;
  };

  button.type = "button";
  button.dataset.enhanced = "";
  show("Copy", "", "copy-note");
  note.setAttribute("role", "status");
  note.dataset.enhanced = "";

  let box = pre.closest(".command");
  if (!box) {
    box = document.createElement("div");
    box.className = "command";
    pre.replaceWith(box);
    box.append(pre);
  }
  box.append(button, note);

  button.addEventListener("click", async () => {
    clearTimeout(timer);
    note.textContent = "";
    // Highlighted code ends each line with a newline, which would run the command on paste.
    const command = code.textContent.trimEnd();
    try {
      await navigator.clipboard.writeText(command);
      show("Copied", "Command copied", "visually-hidden");
      timer = setTimeout(show, 2500, "Copy", "", "copy-note");
    } catch {
      getSelection().selectAllChildren(code);
      show("Copy", "Not copied. The command is selected, so you can copy it yourself.", "copy-note");
    }
  });
}
