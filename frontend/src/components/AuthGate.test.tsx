import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import AuthGate from "./AuthGate";
import { useAuth } from "./authContext";
import { api, type AuthStatus } from "@/lib/api";

vi.mock("@/lib/api", () => ({
  api: {
    authStatus: vi.fn(),
    setup: vi.fn(),
    login: vi.fn(),
    logout: vi.fn(),
  },
}));

const mocked = vi.mocked(api);

function status(over: Partial<AuthStatus>): AuthStatus {
  return {
    auth_enabled: true,
    setup_required: false,
    authenticated: false,
    username: null,
    ...over,
  };
}

function App() {
  const auth = useAuth();
  return (
    <div>
      <p>app content</p>
      {auth?.status.username && (
        <button onClick={() => void auth.logout()}>logout</button>
      )}
    </div>
  );
}

afterEach(() => vi.clearAllMocks());

describe("AuthGate", () => {
  it("shows the app straight away when login is turned off", async () => {
    mocked.authStatus.mockResolvedValue(status({ auth_enabled: false }));
    render(<AuthGate><App /></AuthGate>);
    expect(await screen.findByText("app content")).toBeInTheDocument();
  });

  it("asks for the first account on first run, then opens the app", async () => {
    mocked.authStatus
      .mockResolvedValueOnce(status({ setup_required: true }))
      .mockResolvedValue(status({ authenticated: true, username: "admin" }));
    mocked.setup.mockResolvedValue({} as never);
    render(<AuthGate><App /></AuthGate>);

    await userEvent.type(await screen.findByLabelText("Username"), "admin");
    await userEvent.type(screen.getByLabelText("Password"), "longpassword");
    await userEvent.type(screen.getByLabelText(/Confirm password/), "longpassword");
    await userEvent.click(screen.getByRole("button", { name: "Create account" }));

    expect(mocked.setup).toHaveBeenCalledWith("admin", "longpassword");
    expect(await screen.findByText("app content")).toBeInTheDocument();
  });

  it("refuses mismatched setup passwords without calling the server", async () => {
    mocked.authStatus.mockResolvedValue(status({ setup_required: true }));
    render(<AuthGate><App /></AuthGate>);

    await userEvent.type(await screen.findByLabelText("Username"), "admin");
    await userEvent.type(screen.getByLabelText("Password"), "longpassword");
    await userEvent.type(screen.getByLabelText(/Confirm password/), "different1");
    await userEvent.click(screen.getByRole("button", { name: "Create account" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("do not match");
    expect(mocked.setup).not.toHaveBeenCalled();
  });

  it("shows the login error and stays on the login form", async () => {
    mocked.authStatus.mockResolvedValue(status({}));
    mocked.login.mockRejectedValue(new Error("invalid username or password"));
    render(<AuthGate><App /></AuthGate>);

    await userEvent.type(await screen.findByLabelText("Username"), "admin");
    await userEvent.type(screen.getByLabelText("Password"), "wrong");
    await userEvent.click(screen.getByRole("button", { name: "Log in" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("invalid username");
    expect(screen.queryByText("app content")).not.toBeInTheDocument();
  });

  it("returns to the login form after logout or an expired session", async () => {
    mocked.authStatus.mockResolvedValue(
      status({ authenticated: true, username: "admin" }),
    );
    mocked.logout.mockResolvedValue({} as never);
    render(<AuthGate><App /></AuthGate>);
    await screen.findByText("app content");

    // A 401 from any API call makes the gate re-check.
    mocked.authStatus.mockResolvedValue(status({}));
    window.dispatchEvent(new Event("transflator:unauthorized"));
    expect(await screen.findByRole("button", { name: "Log in" })).toBeInTheDocument();

    mocked.authStatus.mockResolvedValue(
      status({ authenticated: true, username: "admin" }),
    );
    window.dispatchEvent(new Event("transflator:unauthorized"));
    const logoutButton = await screen.findByRole("button", { name: "logout" });
    mocked.authStatus.mockResolvedValue(status({}));
    await userEvent.click(logoutButton);
    await waitFor(() => expect(mocked.logout).toHaveBeenCalled());
    expect(await screen.findByRole("button", { name: "Log in" })).toBeInTheDocument();
  });
});
