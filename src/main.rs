mod api;
mod app;
mod config;
mod flows;
#[cfg(test)]
mod live;
mod ui;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event};
use ratatui::DefaultTerminal;
use std::time::Duration;

fn main() -> Result<()> {
    let mut app = app::App::new();
    let mut terminal = ratatui::init(); // also installs a panic hook that restores the terminal
    let res = run(&mut terminal, &mut app);
    ratatui::restore();
    res
}

fn run(terminal: &mut DefaultTerminal, app: &mut app::App) -> Result<()> {
    while !app.quit {
        terminal.draw(|f| ui::draw(f, app))?;
        if let Event::Key(k) = event::read()? {
            app.on_key(k);
            if app.drain {
                // Discard key events queued while a blocking request was in flight.
                while event::poll(Duration::from_millis(0))? {
                    let _ = event::read()?;
                }
                app.drain = false;
            }
        }
    }
    Ok(())
}
