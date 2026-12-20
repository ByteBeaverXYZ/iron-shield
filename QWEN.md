# Iron Shield Project Documentation

## Project Overview

Iron Shield is a Rust-based web application that serves as a customizable launcher & uptime monitor. The application provides a clean, minimal interface with integrated features like bookmark-style links to monitored websites.

The project is built using the Axum web framework and utilizes the Askama templating engine for server-side rendering. It follows a modular architecture with separate concerns for configuration, site management, and web server functionality.

## Architecture

The application follows a modular design with the following components:

### Core Modules

- `main.rs`: Application entry point that initializes and runs the server
- `server.rs`: Handles HTTP server setup and routing
- `index.rs`: Generates the main index page using template data
- `config.rs`: Manages application configuration and settings
- `uptime.rs`: Handles uptime monitoring functionality
- `error.rs`: Error handling and management
- `lib.rs`: Library module containing shared functionality

### Frontend Assets

- `frontend/src`: Source for JavaScript, CSS, and icons bundled via Rspack
- `templates/`: Askama templates for server-side rendering

### Dependencies

The project uses several key Rust crates:

- `axum`: Web framework for building the server
- `askama`: Template engine for HTML generation with Axum integration
- `askama_axum`: Axum integration for Askama templates
- `serde`: Serialization/deserialization support with derive features
- `serde_json`: JSON serialization/deserialization
- `tokio`: Asynchronous runtime with full features
- `tokio-stream`: Stream utilities for Tokio
- `tower-http`: HTTP service utilities with filesystem support
- `tracing`: Application tracing and logging
- `tracing-subscriber`: Tracing subscriber with environment filtering
- `json5`: JSON5 format support
- `reqwest`: HTTP client with JSON support
- `rand`: Random number generation
- `notify`: File system watching and notifications

## Features

### Site Bookmarks

- Organized list of bookmarked websites
- Each site includes a name, URL, icon, and tags
- Tags provide categorization for the sites

## Building and Running

To build and run the Iron Shield application:

1. **Prerequisites**:
   - Rust programming language (latest stable version)
   - Cargo package manager
   - Just command runner

2. **Build and Run**:

   ```bash
   just run
   ```

   This will compile the project and start the server.

3. **Access the Application**:
   - The application will be available at `http://0.0.0.0:3000`
   - The server will display a message confirming the launch address

4. **Development**:
   - For development, you can use `just check` to format, lint with clippy, and run tests
   - Use `just test` to run unit tests
   - Use `just test-integration` to run integration tests with Playwright
   - Use `just fmt` to format the code according to Rust standards
   - Use `just clippy` to run the linter with pedantic warnings

5. **Additional Just Commands**:
   - `just build`: Compile the project without running it
   - `just clean`: Remove build artifacts
   - `just check`: Run format, clippy, and test in sequence
   - `just test-integration`: Run integration tests specifically

## Integration Testing

The project includes integration tests to verify the application's behavior, with a framework in place for browser-based tests using Playwright.rs.

### Running Integration Tests

To run the integration tests:

```bash
just test-integration
```

### Current Integration Tests

The current integration tests include:

1. `test_server_startup` - Verifies that the server starts and responds to HTTP requests
2. `test_config_loading` - Verifies that custom configurations are loaded correctly
3. `playwright_test_template` - A template showing how Playwright tests would be structured

### Adding More Integration Tests

To add more integration tests:

1. Add new test functions to `tests/playwright_test.rs`
2. Use the existing test functions as a template
3. Remember to start the server and wait for it to be ready before testing
4. Always clean up resources (terminate server processes, remove temporary config files)
5. Consider using temporary configuration files that don't affect the main config

### Adding Playwright Tests

The initial attempt to implement browser automation tests using Playwright.rs faced compatibility issues with ARM64 architecture, specifically with Chromium not being supported on macOS ARM64. The current integration test has been modified to use HTTP requests to verify functionality instead of browser automation.

If browser automation is required in the future:

1. Consider updating to a newer version of Playwright for Rust that has better ARM64 support
2. Use an alternative browser automation library that supports ARM64
3. Implement browser-based tests that can run in CI environments

### Important Notes

- Integration tests start the actual Iron Shield server on port 3001
- Tests perform HTTP requests to verify functionality
- The tests clean up after themselves, but make sure to terminate server processes
- Test configuration files are removed after tests to avoid conflicts

## Configuration

The application configuration is currently hardcoded in the `config.rs` file but follows a pattern that could support external configuration. The configuration includes:

- `site_name`: Name displayed in the page title

## Development Conventions

### Code Structure

- Modules are organized by functionality rather than technical layer
- Each module handles a specific concern within the application
- Configuration is centralized to make changes easier

### Styling

- Minimal dark theme with #333 background and #ccc text
- Responsive design elements using flexbox
- Tag styling with blue backgrounds and rounded corners

### Frontend JavaScript

- Event handling for page lifecycle
- Data attributes used to pass configuration from backend to frontend

### Template System

- Askama templates provide type-safe HTML generation
- Template variables are passed from backend structs
- Conditional rendering using template match expressions

## File Structure

```
iron_shield/
├── Cargo.toml          # Project dependencies and metadata
├── Cargo.lock          # Locked dependency versions
├── Justfile            # Just command definitions
├── src/                # Source code
│   ├── main.rs         # Application entry point
│   ├── server.rs       # HTTP server and routing
│   ├── index.rs        # Index page generation
│   ├── config.rs       # Configuration management
│   ├── uptime.rs       # Uptime monitoring functionality
│   ├── error.rs        # Error handling and management
│   └─── lib.rs         # Library module with shared functionality
├── templates/          # HTML templates
│   └── index.html      # Main page template
├── frontend/           # Frontend assets bundled by Rspack
│   └── src/
│       ├── index.js    # Client-side JavaScript entry
│       ├── style.css   # Shared styling imported by the bundle
│       └── favicon.svg # Dashboard icon
├── build.rs            # Rspack build script
└── QWEN.md            # This documentation file
└── QWEN.md            # This documentation file
```

## Potential Enhancements

- External configuration file support (JSON, YAML, etc.)
- Database integration for persistent site and configuration storage
- User authentication and multi-user support
- More sophisticated weather integration
- Bookmark management UI
- Additional theme options
