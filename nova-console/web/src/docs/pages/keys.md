A key is the password of a program. It decides which database a request is for, so the address is the same for everybody: `{{url}}/v1`

## Use a key

Send it with each request, in the header `Authorization`:

```text
Authorization: Bearer {{key}}
```

Don't write it into your code, because code is shared and copied. Put it into an environment variable, or wherever your system keeps secrets:

```bash tab="curl"
export NOVA_KEY="{{key}}"
curl {{url}}/v1/query \
  -H "Authorization: Bearer $NOVA_KEY" \
  -H "Content-Type: application/json" \
  -d '{"command": "LIST METRICS"}'
```
```python tab="Python"
import os

import requests

answer = requests.post(
    "{{url}}/v1/query",
    headers={"Authorization": f"Bearer {os.environ['NOVA_KEY']}"},
    json={"command": "LIST METRICS"},
)
print(answer.json())
```
```javascript tab="JavaScript"
const answer = await fetch("{{url}}/v1/query", {
  method: "POST",
  headers: {
    Authorization: `Bearer ${process.env.NOVA_KEY}`,
    "Content-Type": "application/json",
  },
  body: JSON.stringify({ command: "LIST METRICS" }),
});
console.log(await answer.json());
```

## What a key can do

A new database comes with a key that can read and write. Make others on the page **Connect** of the database, and choose what each is allowed to do:

| Key | Good for |
| --- | --- |
| Write only | A sensor or a server. If somebody finds it, they can't read your data |
| Read only | A chart or a report. If somebody finds it, they can't change your data |
| Read and write | A program that does both |

**Give each program its own key**, with a name that says what uses it. You can then delete one without stopping the others, and see when each was last used. A database can have {{limits.keys}} keys.

Nobody can create, change, or delete a database with a key. That needs your account.

## If a key is lost

The console stores only a fingerprint of each key, so it can't show one again. If you lost a key, or somebody else may have seen it:

1. Make a new key on the page **Connect**.
2. Put it into your program.
3. Delete the old one. It stops working at once.

## Keep a key out of web pages

Everything in a web page or a phone app can be read by whoever uses it, also a key. For that reason, browsers can't send requests to the API from other websites. Let your own server ask Nova, and send the result to the page.
