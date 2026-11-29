# GitHub Pages

The landing page lives in this folder and is published as
<https://hello29384.github.io/scprp-map-importer/>.

## Enable it once

1. Open the repository's **Settings → Pages**.
2. Under **Build and deployment**, set **Source** to **Deploy from a branch**.
3. Choose **Branch: `main`** and **folder: `/docs`**, then save.

`.nojekyll` is included so GitHub Pages publishes every file in this folder
without running Jekyll.

## Updating the page

Edit `docs/index.html` or `docs/styles.css` and push to `main`. GitHub Pages
republishes automatically; there is no separate build step.
