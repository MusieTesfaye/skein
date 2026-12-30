// Shows the mistakes that `skein check` finds when a file is opened or saved, and formats with `skein fmt`.
const vscode = require("vscode");
const { execFile } = require("child_process");
const path = require("path");

const compiler = () => vscode.workspace.getConfiguration("skein").get("path", "skein");

/** The mistakes in what the compiler wrote, as [{ file, line, column, text }], counted from 0. */
function mistakes(output) {
  const found = [];
  const pattern = /^error: (.*)\n\s*--> (.*):(\d+):(\d+)$/gm;
  for (const m of output.matchAll(pattern)) {
    found.push({ text: m[1], file: m[2], line: Number(m[3]) - 1, column: Number(m[4]) - 1 });
  }
  return found;
}

function activate(context) {
  const shown = vscode.languages.createDiagnosticCollection("skein");
  // The files that got mistakes from checking a file, to take them away again.
  const from = new Map();

  function check(document) {
    if (document.languageId !== "skein" || document.uri.scheme !== "file") return;
    const file = document.uri.fsPath;
    const cwd = path.dirname(file);
    execFile(compiler(), ["check", file], { cwd }, (error, _out, errors) => {
      if (error && error.code === "ENOENT") {
        vscode.window.showWarningMessage("Cannot find the skein compiler. Set skein.path to where it is.");
        return;
      }
      for (const old of from.get(file) || []) shown.delete(vscode.Uri.file(old));
      const files = new Map();
      for (const m of mistakes(errors)) {
        const where = path.resolve(cwd, m.file);
        const range = new vscode.Range(m.line, m.column, m.line, m.column + 1);
        if (!files.has(where)) files.set(where, []);
        files.get(where).push(new vscode.Diagnostic(range, m.text, vscode.DiagnosticSeverity.Error));
      }
      for (const [where, list] of files) shown.set(vscode.Uri.file(where), list);
      from.set(file, [...files.keys()]);
    });
  }

  function format(document) {
    return new Promise((resolve) => {
      const child = execFile(compiler(), ["fmt", "-"], (error, out) => {
        if (error) return resolve([]);
        const all = new vscode.Range(0, 0, document.lineCount, 0);
        resolve([vscode.TextEdit.replace(all, out)]);
      });
      child.stdin.on("error", () => {});
      child.stdin.end(document.getText());
    });
  }

  context.subscriptions.push(
    shown,
    vscode.workspace.onDidOpenTextDocument(check),
    vscode.workspace.onDidSaveTextDocument(check),
    vscode.languages.registerDocumentFormattingEditProvider("skein", { provideDocumentFormattingEdits: format }),
  );
  vscode.workspace.textDocuments.forEach(check);
}

module.exports = { activate, mistakes };
