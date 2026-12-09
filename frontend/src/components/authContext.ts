import { createContext, useContext } from "react";
import type { AuthStatus } from "@/lib/api";

export interface AuthContextValue {
  status: AuthStatus;
  logout: () => Promise<void>;
}

export const AuthContext = createContext<AuthContextValue | null>(null);

/** Login state for components inside the gate (null outside it, e.g. tests). */
export function useAuth(): AuthContextValue | null {
  return useContext(AuthContext);
}
