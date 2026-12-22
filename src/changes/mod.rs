//! `citadel changes`: rank the recorded Page changes by whether they are likely to break
//! something. Offline and read-only: it reads the last diff and the current content.

#[cfg_attr(not(test), allow(dead_code))]
mod signals;
