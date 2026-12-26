#!/usr/bin/env bash
#
# Kaiku Development Environment Setup
#
# This script sets up the complete development environment:
# - Checks for required tools
# - Creates .env file with secure defaults
# - Starts Docker/Podman services (PostgreSQL, Valkey)
# - Runs database migrations
# - Installs frontend dependencies
#
# Supports: Debian/Ubuntu, Fedora, Fedora Atomic (Silverblue/Kinoite)
#
# Usage: ./scripts/dev-setup.sh [--clean] [--no-docker] [--no-client]
#
# Note: On Fedora Atomic, run this script inside a Distrobox or Toolbx container.
#

set -euo pipefail

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# Script directory
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

# Options
CLEAN=false
NO_DOCKER=false
NO_CLIENT=false

# Parse arguments
for arg in "$@"; do
    case $arg in
        --clean)
            CLEAN=true
            shift
            ;;
        --no-docker)
            NO_DOCKER=true
            shift
            ;;
        --no-client)
            NO_CLIENT=true
            shift
            ;;
        --help|-h)
            echo "Usage: $0 [OPTIONS]"
            echo ""
            echo "Options:"
            echo "  --clean      Remove existing .env and Docker volumes before setup"
            echo "  --no-docker  Skip Docker services setup"
            echo "  --no-client  Skip client bun install"
            echo "  --help, -h   Show this help message"
            exit 0
            ;;
        *)
            echo "Unknown option: $arg"
            exit 1
            ;;
    esac
done

# Logging functions
log_info() {
    echo -e "${BLUE}[INFO]${NC} $1"
}

log_success() {
    echo -e "${GREEN}[SUCCESS]${NC} $1"
}

log_warn() {
    echo -e "${YELLOW}[WARN]${NC} $1"
}

log_error() {
    echo -e "${RED}[ERROR]${NC} $1"
}

# Check if a command exists
check_command() {
    if command -v "$1" &> /dev/null; then
        return 0
    else
        return 1
    fi
}

# Check required version
check_version() {
    local cmd=$1
    local min_version=$2
    local current_version=$3

    if [[ "$(printf '%s\n' "$min_version" "$current_version" | sort -V | head -n1)" == "$min_version" ]]; then
        return 0
    else
        return 1
    fi
}

echo ""
echo "======================================"
echo "  Kaiku Development Setup"
echo "======================================"
echo ""

# =============================================================================
# Step 1: Check Required Tools
# =============================================================================
log_info "Checking required tools..."

MISSING_TOOLS=()

# Check Rust
if check_command rustc; then
    RUST_VERSION=$(rustc --version | grep -oP '\d+\.\d+\.\d+' | head -1)
    MIN_RUST=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' "${PROJECT_ROOT}/Cargo.toml")
    if check_version rustc "$MIN_RUST" "$RUST_VERSION"; then
        log_success "Rust $RUST_VERSION"
    else
        log_error "Rust $RUST_VERSION found, but ${MIN_RUST}+ required"
        echo "  Update with: rustup update stable"
        MISSING_TOOLS+=("Rust ${MIN_RUST}+ (current: $RUST_VERSION)")
    fi
else
    MISSING_TOOLS+=("rustc (https://rustup.rs)")
fi

# Check Cargo
if check_command cargo; then
    log_success "Cargo $(cargo --version | grep -oP '\d+\.\d+\.\d+' | head -1)"
else
    MISSING_TOOLS+=("cargo (https://rustup.rs)")
fi

# Check Bun
if check_command bun; then
    log_success "Bun $(bun --version)"
else
    MISSING_TOOLS+=("bun (curl -fsSL https://bun.sh/install | bash)")
fi

# Check Node.js (still needed for Playwright)
if check_command node; then
    NODE_VERSION=$(node --version | grep -oP '\d+' | head -1)
    if [[ "$NODE_VERSION" -ge 18 ]]; then
        log_success "Node.js $(node --version) (for Playwright)"
    else
        log_warn "Node.js $(node --version) found, but v18+ recommended for Playwright"
    fi
else
    log_warn "Node.js not found (optional, needed for Playwright tests)"
fi

# Check Docker or Podman
if ! $NO_DOCKER; then
    CONTAINER_ENGINE=""
    COMPOSE_CMD=""  # Will be set below; empty means not found
    if check_command docker; then
        CONTAINER_ENGINE="docker"
        log_success "Docker $(docker --version | grep -oP '\d+\.\d+\.\d+' | head -1)"
    elif check_command podman; then
        CONTAINER_ENGINE="podman"
        log_success "Podman $(podman --version | grep -oP '\d+\.\d+\.\d+' | head -1)"
    else
        # Check if we're on Fedora Atomic
        if [[ -f /run/ostree-booted ]]; then
            log_warn "On Fedora Atomic, run this script inside a Distrobox or Toolbx container."
        fi
        MISSING_TOOLS+=("docker or podman (https://docs.docker.com/get-docker/ or https://podman.io)")
    fi

    # Check Docker/Podman Compose
    if [[ "$CONTAINER_ENGINE" == "docker" ]] && docker compose version &> /dev/null; then
        log_success "Docker Compose $(docker compose version | grep -oP '\d+\.\d+\.\d+' | head -1)"
        COMPOSE_CMD="docker compose"
    elif [[ "$CONTAINER_ENGINE" == "podman" ]] && check_command podman-compose; then
        log_success "Podman Compose $(podman-compose --version 2>/dev/null | grep -oP '\d+\.\d+\.\d+' | head -1 || echo "available")"
        COMPOSE_CMD="podman-compose"
    elif check_command docker-compose; then
        log_success "Docker Compose (standalone)"
        COMPOSE_CMD="docker-compose"
    else
        MISSING_TOOLS+=("docker compose or podman-compose")
    fi
fi

# Check sqlx-cli (optional but recommended)
if check_command sqlx; then
    log_success "sqlx-cli $(sqlx --version | grep -oP '\d+\.\d+\.\d+' | head -1)"
    HAS_SQLX=true
else
    log_warn "sqlx-cli not found (optional, install with: cargo install sqlx-cli)"
    HAS_SQLX=false
fi

# Check openssl (creates the JWT key pair)
if check_command openssl; then
    log_success "OpenSSL $(openssl version | grep -oP '\d+\.\d+\.\d+' | head -1)"
else
    MISSING_TOOLS+=("openssl")
fi

# Exit if required tools are missing
if [[ ${#MISSING_TOOLS[@]} -gt 0 ]]; then
    echo ""
    log_error "Missing required tools:"
    for tool in "${MISSING_TOOLS[@]}"; do
        echo "  - $tool"
    done
    echo ""
    echo "Please install the missing tools and run this script again."
    exit 1
fi

echo ""

# =============================================================================
# Step 2: Clean (if requested)
# =============================================================================
if $CLEAN; then
    log_info "Cleaning previous setup..."

    # Remove .env
    if [[ -f "${PROJECT_ROOT}/.env" ]]; then
        rm "${PROJECT_ROOT}/.env"
        log_success "Removed .env"
    fi

    # Stop and remove Docker/Podman volumes
    if ! $NO_DOCKER; then
        cd "${PROJECT_ROOT}"
        ${COMPOSE_CMD:-docker compose} -f docker-compose.dev.yml down -v 2>/dev/null || true
        log_success "Removed container volumes"
    fi

    echo ""
fi

# =============================================================================
# Step 3: Create .env file
# =============================================================================
log_info "Setting up environment configuration..."

ENV_FILE="${PROJECT_ROOT}/.env"

if [[ -f "$ENV_FILE" ]] && ! $CLEAN; then
    log_warn ".env file already exists, skipping (use --clean to regenerate)"
else
    # The server signs its tokens with an Ed25519 key pair (base64 of the PEM)
    JWT_PEM=$(openssl genpkey -algorithm Ed25519)
    JWT_PRIVATE_KEY=$(printf '%s\n' "$JWT_PEM" | base64 | tr -d '\n')
    JWT_PUBLIC_KEY=$(printf '%s\n' "$JWT_PEM" | openssl pkey -pubout | base64 | tr -d '\n')

    cat > "$ENV_FILE" << EOF
# Kaiku Development Environment
# Generated by dev-setup.sh on $(date -Iseconds)
#
# DO NOT COMMIT THIS FILE

# =============================================================================
# Database & Services
# =============================================================================

DATABASE_URL=postgres://voicechat:voicechat_dev@localhost:5433/voicechat
# Valkey uses the Redis protocol
REDIS_URL=redis://localhost:6379

# =============================================================================
# Authentication
# =============================================================================

# Ed25519 key pair for the tokens
JWT_PRIVATE_KEY=${JWT_PRIVATE_KEY}
JWT_PUBLIC_KEY=${JWT_PUBLIC_KEY}

# Encrypts authenticator secrets; without it those and SSO are off
MFA_ENCRYPTION_KEY=$(openssl rand -hex 32)

# Token expiry (seconds)
JWT_ACCESS_EXPIRY=900
JWT_REFRESH_EXPIRY=604800

# =============================================================================
# Server
# =============================================================================

BIND_ADDRESS=0.0.0.0:8080
# Address of the web client (bun run dev); passkeys are bound to it
PUBLIC_URL=https://localhost:5173
RUST_LOG=vc_server=debug,tower_http=debug,sqlx=warn

# =============================================================================
# S3 Storage (RustFS for development)
# =============================================================================

S3_ENDPOINT=http://localhost:9000
S3_BUCKET=voicechat
AWS_ACCESS_KEY_ID=rustfsdev
AWS_SECRET_ACCESS_KEY=rustfsdev_secret

# =============================================================================
# WebRTC
# =============================================================================

STUN_SERVER=stun:stun.l.google.com:19302
# TURN_SERVER=
# TURN_USERNAME=
# TURN_CREDENTIAL=

# =============================================================================
# OIDC (Optional - leave empty to disable)
# =============================================================================

# OIDC_ISSUER_URL=
# OIDC_CLIENT_ID=
# OIDC_CLIENT_SECRET=

# =============================================================================
# Email (MailHog for development)
# =============================================================================

SMTP_HOST=localhost
SMTP_PORT=1025
SMTP_TLS=none
# The server sends mail only when all of these are set
# SMTP_USERNAME=dev
# SMTP_PASSWORD=dev
# SMTP_FROM=kaiku@localhost
EOF

    log_success "Created .env with secure defaults"
fi

echo ""

# =============================================================================
# Step 4: Start Container Services
# =============================================================================
if ! $NO_DOCKER; then
    log_info "Starting container services..."

    cd "${PROJECT_ROOT}"

    ${COMPOSE_CMD:-docker compose} -f docker-compose.dev.yml up -d

    log_info "Waiting for services to be healthy..."

    # Determine exec command (docker exec or podman exec)
    EXEC_CMD="${CONTAINER_ENGINE:-docker} exec"

    # Wait for PostgreSQL
    echo -n "  PostgreSQL: "
    for i in {1..30}; do
        if $EXEC_CMD canis-dev-postgres pg_isready -U voicechat -d voicechat &> /dev/null; then
            echo -e "${GREEN}ready${NC}"
            break
        fi
        if [[ $i -eq 30 ]]; then
            echo -e "${RED}timeout${NC}"
            log_error "PostgreSQL failed to start"
            exit 1
        fi
        sleep 1
        echo -n "."
    done

    # Wait for Valkey
    echo -n "  Valkey: "
    for i in {1..30}; do
        if $EXEC_CMD canis-dev-valkey valkey-cli ping &> /dev/null; then
            echo -e "${GREEN}ready${NC}"
            break
        fi
        if [[ $i -eq 30 ]]; then
            echo -e "${RED}timeout${NC}"
            log_error "Valkey failed to start"
            exit 1
        fi
        sleep 1
        echo -n "."
    done

    log_success "All container services are running"
    echo ""
    echo "  Services:"
    echo "    - PostgreSQL: localhost:5433 (user: voicechat, pass: voicechat_dev)"
    echo "    - Valkey:     localhost:6379"
    echo "  Optional (file uploads, mail): start with --profile all, which adds"
    echo "    - RustFS:     localhost:9000 (console: localhost:9001/rustfs/console/index.html)"
    echo "    - MailHog:    localhost:8025 (SMTP: localhost:1025)"
    echo ""
fi

# =============================================================================
# Step 5: Run Database Migrations
# =============================================================================
cd "${PROJECT_ROOT}"

if $HAS_SQLX; then
    log_info "Running database migrations..."
    # DATABASE_URL comes from .env, not from the shell that runs this script
    env -u DATABASE_URL sqlx database create 2>/dev/null || true
    env -u DATABASE_URL sqlx migrate run --source server/migrations
    log_success "Migrations completed"
else
    log_info "Without sqlx-cli the server applies the migrations when it starts"
fi

echo ""

# =============================================================================
# Step 6: Install Client Dependencies
# =============================================================================
if ! $NO_CLIENT; then
    log_info "Installing client dependencies..."

    cd "${PROJECT_ROOT}/client"
    bun install
    log_success "Client dependencies installed"
    echo ""
fi

# =============================================================================
# Step 7: Build Check
# =============================================================================
log_info "Running cargo check (this may take a while on first run)..."

cd "${PROJECT_ROOT}"
cargo check 2>&1 | head -20 || {
    log_warn "Cargo check showed some warnings/errors (see output above)"
}

echo ""

# =============================================================================
# Done!
# =============================================================================
echo "======================================"
echo -e "  ${GREEN}Setup Complete!${NC}"
echo "======================================"
echo ""
echo "Quick Start:"
echo ""
echo "  # Terminal 1: Start the server"
echo "  cargo run -p vc-server"
echo ""
echo "  # Terminal 2: Start the client (dev mode)"
echo "  cd client && bun run tauri dev"
echo ""
echo "Useful commands:"
echo ""
echo "  make dev          # Start server in watch mode"
echo "  make client       # Start client in dev mode"
echo "  make test         # Run all tests"
echo "  make check        # Run cargo check + clippy"
echo "  make db-reset     # Reset database"
echo "  make docker-logs  # View Docker logs"
echo ""
echo "Environment:"
echo ""
echo "  Server:    http://localhost:8080"
echo "  Web client: https://localhost:5173"
echo ""
