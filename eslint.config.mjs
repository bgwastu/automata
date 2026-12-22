// Catches misspelled names and leftovers in the dashboard and demo, which have no build step.
const names = (list) => Object.fromEntries(list.split(" ").map((name) => [name, "readonly"]));

const rules = {
  "no-undef": "error",
  "no-unused-vars": ["error", { caughtErrors: "none" }],
  "no-unreachable": "error",
  "no-dupe-keys": "error",
};

export default [
  {
    files: ["ui/**/*.js"],
    languageOptions: {
      sourceType: "module",
      globals: names(
        "AbortController AbortSignal Date EventSource Image Intl Map Math Node Set URL URLSearchParams WeakMap " +
        "cancelAnimationFrame clearInterval clearTimeout document fetch history location navigator performance " +
        "requestAnimationFrame setInterval setTimeout window",
      ),
    },
    rules,
  },
  {
    files: ["demo/**/*.mjs"],
    languageOptions: {
      sourceType: "module",
      globals: names("Array Date Math Object ReadableStream Request Response TextEncoder URL clearTimeout setTimeout"),
    },
    rules,
  },
];
