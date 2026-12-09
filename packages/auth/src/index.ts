import { db } from "@microflow/db";
import * as schema from "@microflow/db/schema/auth";
import { acceptInvites } from "@microflow/db/flow-invitation";
import { env } from "@microflow/env/server";
import { polar, checkout, portal } from "@polar-sh/better-auth";
import { betterAuth } from "better-auth";
import { drizzleAdapter } from "better-auth/adapters/drizzle";
import { bearer, emailOTP } from "better-auth/plugins";

import { Resend } from "resend";

import { polarClient } from "./lib/payments";

const resend = new Resend(env.RESEND_API_KEY);

const isDev = env.NODE_ENV === "development";

export const auth = betterAuth({
  database: drizzleAdapter(db, {
    provider: "pg",

    schema: schema,
  }),
  trustedOrigins: [
    ...env.CORS_ORIGINS,
    // Tauri app origins
    "tauri://localhost",
    "https://tauri.localhost",
    // Tauri v2 on Windows uses http://tauri.localhost (useHttpsScheme defaults to false)
    "http://tauri.localhost",
    ...(isDev ? ["http://localhost:3001"] : []),
  ],
  session: {
    // A signed copy of the session rides in a second cookie, so a request
    // that carries it is authenticated without a database read. It is trusted
    // for five minutes: a session revoked elsewhere (sign-out on another
    // device) keeps working on this one for at most that long. Sign-out on
    // this device clears the cookie with the session.
    //
    // Only the session lookup is cached. What a user may do to a flow is
    // checked against the database on every call (`requireFlowAccess`), and
    // the collaboration socket asks for the session uncached when it opens.
    // A bearer token (the desktop app) carries no such cookie and is looked
    // up each time, until a response has handed that client the cookie too.
    cookieCache: {
      enabled: true,
      maxAge: 5 * 60,
    },
  },
  databaseHooks: {
    user: {
      create: {
        // When an invited email finally signs up, convert any pending flow
        // invites into real collaborator rows so they get access on first login.
        after: async (user) => {
          await acceptInvites(user.email, user.id);
        },
      },
    },
  },
  advanced: {
    defaultCookieAttributes: {
      // Use 'lax' in dev for Tauri compatibility, 'none' in production
      sameSite: isDev ? "lax" : "none",
      secure: !isDev,
      httpOnly: true,
    },
  },
  plugins: [
    bearer(),
    emailOTP({
      async sendVerificationOTP({ email, otp }) {
        const { error } = await resend.emails.send({
          from: env.EMAIL_FROM,
          to: email,
          subject: "Your Microflow sign-in code",
          html: `<p>Your sign-in code is: <strong>${otp}</strong></p><p>This code expires in 5 minutes.</p>`,
        });
        if (error) {
          console.error("[OTP] Failed to send:", error);
          throw new Error("Failed to send verification email");
        }
      },
    }),
    polar({
      client: polarClient,
      createCustomerOnSignUp: true,
      enableCustomerPortal: true,
      use: [
        checkout({
          products: [
            ...(env.POLAR_SUPPORTER_PRODUCT_ID
              ? [{ productId: env.POLAR_SUPPORTER_PRODUCT_ID, slug: "supporter" }]
              : []),
            ...(env.POLAR_DONATION_PRODUCT_ID
              ? [{ productId: env.POLAR_DONATION_PRODUCT_ID, slug: "donation" }]
              : []),
          ],
          successUrl: env.POLAR_SUCCESS_URL,
          authenticatedUsersOnly: true,
        }),
        portal(),
      ],
    }),
  ],
});
