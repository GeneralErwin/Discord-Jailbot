module.exports = {
  apps: [{
    name: "baby",
    script: "./target/release/discord-bot",
    cwd: "/root/Coughing Baby VS hydrogen bomb",
    restart_delay: 3000,
    env: {
      RUST_LOG: "info"
    }
  }]
};
