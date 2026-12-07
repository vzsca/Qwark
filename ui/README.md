# Qwark workspace UI

The UI is served by Qwark Core as **separate HTML document navigations**. Each route returns the shared shell from `index.html` with one page fragment inserted by Core; the browser performs a normal navigation when a sidebar link is followed. Page content, stylesheets and JavaScript modules remain separate files.

| URL | Page fragment | Stylesheet | Module |
|---|---|---|---|
| `/` | `pages/chat.html` | `css/chat.css` | `js/pages/chat.js` |
| `/chat/<uuid>` | `pages/chat.html` | `css/chat.css` | `js/pages/chat.js` |
| `/skills-tools` | `pages/skills-tools.html` | `css/skills-tools.css` | `js/pages/skills-tools.js` |
| `/models` | `pages/models.html` | `css/models.css` | `js/pages/models.js` |
| `/status` | `pages/status.html` | `css/status.css` | `js/pages/status.js` |

`index.html` is the shared document template (authentication screen, sidebar, header and approval dialog). Core inserts the selected page fragment and fills the page metadata before returning the document. `css/base.css` and the shared JavaScript modules provide common behavior.

Each page module exports `mount(root, params)`. Only the module for the requested page is loaded. Conversation IDs are kept in `/chat/<uuid>` so direct links and browser refreshes reopen the same conversation.

When adding a UI file, register it in `UI_ASSETS` in `crates/qwark-core/src/api.rs`. A unit test checks that every UI source file (except this README and the shared `index.html` template) is embedded.
