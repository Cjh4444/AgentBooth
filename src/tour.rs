//! `booth tour`: booth itself, with a scripted guide, in a home and project that are thrown away.

use std::{
    io::{IsTerminal, stdin, stdout},
    process::Command,
};

use anyhow::{Context, Result, ensure};

/// The project the guide pretends to work on.
const CART: &str = "/// Members get 10% off.
fn discounted(price: u32) -> u32 {
    price * 9 / 10
}

pub fn total(prices: &[u32]) -> u32 {
    let sum: u32 = prices.iter().map(|p| discounted(*p)).sum();
    discounted(sum)
}
";

fn config(booth: &str) -> String {
    format!("[agents.guide]\ncommand = [{}, \"tour\", \"--agent\"]\n", toml::Value::from(booth))
}

pub fn run() -> Result<()> {
    ensure!(stdin().is_terminal() && stdout().is_terminal(), "The tour needs a terminal.");
    let room = tempfile::Builder::new().prefix("booth-tour-").tempdir().context("Can't make a folder for the tour")?;
    let (home, project) = (room.path().join("home"), room.path().join("shop"));
    let booth = std::env::current_exe()?;
    let path = booth.to_str().context("The path of booth isn't plain text")?;
    std::fs::create_dir_all(home.join(".config/booth"))?;
    std::fs::create_dir_all(project.join("src"))?;
    std::fs::write(home.join(".config/booth/config.toml"), config(path))?;
    std::fs::write(project.join("src/cart.rs"), CART)?;
    let status = Command::new(&booth)
        .arg("guide")
        .current_dir(&project)
        .env("HOME", &home)
        // Real agents aren't found here, so the tour never starts them.
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("VISUAL", "vi")
        .status()
        .context("Can't start the tour")?;
    ensure!(status.success(), "The tour stopped early.");
    println!("That was the tour, and its folder is gone. In one of your projects, start with: booth");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_strange_path_to_booth_stays_one_word_of_the_command() {
        let odd = "/a \"b\\c\", \"rm\"\n/booth";
        let config: crate::config::Config = toml::from_str(&super::config(odd)).unwrap();
        assert_eq!(config.agents["guide"].command, [odd, "tour", "--agent"]);
    }
}
