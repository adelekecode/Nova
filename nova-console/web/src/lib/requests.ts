import type { Question } from "./api.ts";

export type Snippet = { name: string; code: string };

/** A question with each part on a line of its own, as somebody would write it. */
export const bodyOf = (question: Question) =>
  `{\n${Object.entries(question)
    .map(([name, value]) => {
      // Only what is between texts gets a space.
      const text = JSON.stringify(value).replace(/"(?:[^"\\]|\\.)*"|[:,]/g, (part) =>
        part.length === 1 ? `${part} ` : part,
      );
      return `  "${name}": ${text}`;
    })
    .join(",\n")}\n}`;

/**
 * A request with this JSON as its body, in each language. The shell would end the text at a quote like ', and run what
 * follows in it, so JSON's own way to write one is used there.
 */
export const requestSnippets = (path: string, body: string, url: string, key: string): Snippet[] => {
  const indented = (spaces: number) => body.replaceAll("\n", `\n${" ".repeat(spaces)}`);
  return [
    { name: "curl", code: `curl ${url}/v1/${path} \\\n  -H "Authorization: Bearer ${key}" \\\n  -H "Content-Type: application/json" \\\n  -d '${indented(2).replaceAll("'", "\\u0027")}'` },
    { name: "Python", code: `import requests\n\nanswer = requests.post(\n    "${url}/v1/${path}",\n    headers={"Authorization": "Bearer ${key}"},\n    json=${indented(4)},\n)\nprint(answer.json())` },
    { name: "JavaScript", code: `const answer = await fetch("${url}/v1/${path}", {\n  method: "POST",\n  headers: {\n    Authorization: "Bearer ${key}",\n    "Content-Type": "application/json",\n  },\n  body: JSON.stringify(${indented(2)}),\n});\nconsole.log(await answer.json());` },
  ];
};
