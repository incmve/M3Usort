# TMDB features

[← README](../README.md)

All under **Admin → Settings → TMDB**, off by default, and only with a TMDB key.

| Setting | What it does |
|---|---|
| Search TMDB when adding to the wanted list | You pick the right title (poster, year). The wanted entry keeps its TMDB id, so it is found whatever your provider calls it. "None of these" adds your text as before. |
| Discover page | Trending, popular and coming-soon titles, showing what your provider has, what is in your library and what is wanted. **Discover** only shows in the menu when this is on. Guests need *Browse* (and *Add titles* / *Wanted list* for the buttons). |
| Import my TMDB watchlist | Each VOD run adds new watchlist titles to the wanted list. A title is imported once: remove it from the wanted list and it stays off. |

## Connecting your TMDB account

Only needed for the watchlist. While the watchlist box is ticked and no account is connected, the **Connect TMDB account** button is red. It sends you to themoviedb.org to approve, then back to M3Usort, and switches the import on. M3Usort keeps the session (encrypted, like your other secrets) and only reads your watchlist. **Disconnect** ends the session at TMDB too.

The way back must reach M3Usort at the address you used to click *Connect* (for example your zoraxy address from outside).
